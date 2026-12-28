//! 文件检索后端路由与双轨协调器（Daemon 轨道 + 懒加载互斥 `filesearch-local` Fallback 轨道）。
//!
//! 仅限 `file_search` 插件内部消费：管理 `Unprobed | Daemon | Fallback` 状态机、
//! Fail-Closed 命名管道归属验证、v1 协议握手兼容性检查、在途查询抢占取消、
//! 断线 150 ms 单次重试、30 秒退避探测节流，以及与 `LocalIndexEngine` 的懒加载与互斥切换。

use async_trait::async_trait;
use filesearch_core::QueryExecError;
use filesearch_core::proto::{
    CancelReq, ClientMessage, FrameDecoder, HandshakeReq, PROTOCOL_VERSION, ProtoError,
    ProtoErrorCode, QueryReq, QueryResp, RescanReq, RescanResp, ServerMessage, SortMode, StatusReq,
    StatusResp, decode_server_payload, encode_client_frame,
};
use filesearch_local::LocalIndexEngine;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, WriteHalf};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use super::service_ops::ActionFeedbackPayload;
use crate::core::i18n::I18nManager;

/// 命名管道连接与握手超时（100 ms；避免守护进程卡死时拖慢搜索输入）。
#[cfg(windows)]
const PIPE_CONNECT_TIMEOUT: Duration = Duration::from_millis(100);
/// 管道全忙（`ERROR_PIPE_BUSY`）时的短暂重试轮询间隔。
#[cfg(windows)]
const PIPE_BUSY_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// 单次握手帧往返超时（包含建立后读取 `HandshakeResp`）。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(400);
/// 单次控制/检索帧 I/O 超时（守护进程单卷预算为 3 秒，客户端留足余量）。
const RPC_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 管道写帧超时。
const PIPE_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// 断线后的单次重连等待间隔（150 ms；覆盖守护进程 30 秒空闲断开后的即时恢复）。
const BROKEN_PIPE_RECONNECT_PAUSE: Duration = Duration::from_millis(150);
/// 处于 `Fallback` 状态时再次探测守护进程的节流冷却期（30 秒）。
const REPROBE_COOLDOWN: Duration = Duration::from_secs(30);
/// 单次管道读缓冲区大小。
const READ_BUF_BYTES: usize = 16 * 1024;
/// 守护进程专用写任务命令队列容量（有界背压，避免取消或突发输入无限堆积帧）。
const WRITER_CHANNEL_CAPACITY: usize = 64;

/// 客户端程序语义版本号，用于与守护进程握手返回的 `hare-fs-daemon <version>` 对比提醒升级。
pub(crate) const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 客户端标识名称，随 [`HandshakeReq`] 发送给守护进程用于诊断日志。
fn client_name() -> String {
    format!("Hare {CLIENT_VERSION}")
}

/// 从守护进程 [`HandshakeResp::server_name`] 解析语义版本号（格式为 `"hare-fs-daemon <semver>"`）。
///
/// 无法识别前缀或版本段非数字开头时返回 `None`，避免测试桩名称误报版本不匹配。
pub(crate) fn parse_daemon_version(server_name: &str) -> Option<String> {
    let ver = server_name.trim().strip_prefix("hare-fs-daemon ")?.trim();
    if ver.is_empty() || !ver.chars().next()?.is_ascii_digit() {
        return None;
    }
    Some(ver.to_string())
}

/// 本地目录回退检索输出契约。
#[derive(Debug, Clone, Default)]
pub struct FallbackQueryOutput {
    /// 与守护进程统一格式的查询命中结果（含耗时、总量与不完整标记）。
    pub response: QueryResp,
}

/// 本地目录回退引擎状态摘要（供设置页诊断读取）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FallbackStatusSummary {
    /// 当前是否已启用并在本地监控目录。
    pub active: bool,
    /// 已监控目录数量。
    pub watched_dirs: usize,
    /// 当前已索引条目数。
    pub total_entries: u64,
    /// 是否正在执行引导扫描或增量重扫。
    pub incomplete: bool,
    /// 可读状态说明文本。
    pub note: String,
}

/// 本地目录回退检索失败语义（区分语法非法、在途取消与不可用错误）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackQueryError {
    /// 查询表达式存在 Everything 语法错误。
    InvalidQuery(String),
    /// 查询在完成前被更新的输入抢占取消。
    Cancelled,
    /// 回退引擎当前不可用或执行失败。
    Unavailable(String),
}

/// 本地目录回退配置内存快照（由插件配置与宿主缓存目录更新，绝不单独触发引擎启动）。
#[derive(Debug, Clone, Default)]
struct LocalFallbackConfig {
    /// 监控的个人目录列表。
    roots: Vec<PathBuf>,
    /// 排除遍历与监听的目录名列表。
    excludes: Vec<String>,
    /// 磁盘快照持久化路径（空路径禁用磁盘持久化）。
    snapshot_path: PathBuf,
}

/// 本地回退查询取消 RAII 守卫（仅限 `LocalFallbackEngine::query` 内部使用）。
///
/// 若调用方 Future 在后台阻塞查询完成前被取消或丢弃，析构时自动置位取消令牌
/// 并清理仍指向自身的 `active_cancel` 槽位，避免后台阻塞线程继续空转。
struct LocalCancelGuard<'a> {
    /// 本次查询绑定的取消标志。
    cancel: Arc<AtomicBool>,
    /// 若本次为可抢占查询，指向共享 `active_cancel` 槽位以便析构时精准清理。
    active_cancel: Option<&'a Mutex<Option<Arc<AtomicBool>>>>,
    /// 守卫是否仍处于未完成状态（查询正常返回前应置 `false`）。
    armed: bool,
}

impl Drop for LocalCancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.store(true, Ordering::Release);
        }
        if let Some(slot) = self.active_cancel {
            let mut guard = slot.lock();
            if guard
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &self.cancel))
            {
                *guard = None;
            }
        }
    }
}

/// 生产级跨平台 `filesearch-local` 懒加载回退引擎包装器。
///
/// 严格保证：
/// - 构造、配置更新、`set_enabled(true)` 均不启动后台扫描或监听线程；
/// - 仅在首次回退检索或显式重建时懒启动 [`LocalIndexEngine`]；
/// - 在 Daemon 恢复、插件禁用或应用关停时立即销毁 [`LocalIndexEngine`] 释放内存与监听句柄。
pub struct LocalFallbackEngine {
    /// 当前活跃的本地目录引擎实例；`None` 表示尚未懒启动或已被互斥释放。
    engine: RwLock<Option<Arc<LocalIndexEngine>>>,
    /// 最新同步的目录、排除项与快照路径配置。
    config: RwLock<LocalFallbackConfig>,
    /// 当前插件启用状态；`false` 期间拒绝懒启动。
    enabled: AtomicBool,
    /// 串行化启停/重建/停用转换，避免并发查询与切换竞态残留。
    lifecycle_gate: tokio::sync::Mutex<()>,
    /// 当前在途本地查询的取消令牌（新查询到达时置 `true` 抢占旧查询）。
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl LocalFallbackEngine {
    /// 构造默认懒加载本地回退引擎（零线程、零扫盘、零监听句柄）。
    pub fn new(snapshot_path: PathBuf) -> Self {
        Self {
            engine: RwLock::new(None),
            config: RwLock::new(LocalFallbackConfig {
                roots: Vec::new(),
                excludes: Vec::new(),
                snapshot_path,
            }),
            enabled: AtomicBool::new(true),
            lifecycle_gate: tokio::sync::Mutex::new(()),
            active_cancel: Mutex::new(None),
        }
    }

    /// 抢占正在运行的前序本地查询（若有）。
    fn cancel_active_query(&self) {
        if let Some(prev) = self.active_cancel.lock().take() {
            prev.store(true, Ordering::Release);
        }
    }

    /// 取出当前正在运行的本地引擎并在 `crate::runtime::spawn_blocking` 中销毁，释放监听线程与内存。
    async fn stop_active_engine(&self) {
        self.cancel_active_query();
        let old = self.engine.write().take();
        if let Some(eng) = old {
            let _ = crate::runtime::spawn_blocking(move || drop(eng)).await;
        }
    }

    /// 若尚未激活且处于启用状态，则懒启动 [`LocalIndexEngine`]。
    async fn ensure_started(&self) -> Result<Arc<LocalIndexEngine>, FallbackQueryError> {
        if !self.enabled.load(Ordering::Acquire) {
            return Err(FallbackQueryError::Unavailable(
                "file-search plugin is disabled".to_string(),
            ));
        }
        if let Some(existing) = self.engine.read().as_ref().cloned() {
            return Ok(existing);
        }

        let _gate = self.lifecycle_gate.lock().await;
        if !self.enabled.load(Ordering::Acquire) {
            return Err(FallbackQueryError::Unavailable(
                "file-search plugin is disabled".to_string(),
            ));
        }
        if let Some(existing) = self.engine.read().as_ref().cloned() {
            return Ok(existing);
        }

        let cfg = self.config.read().clone();
        let started = crate::runtime::spawn_blocking(move || {
            Arc::new(LocalIndexEngine::start(
                cfg.roots,
                cfg.excludes,
                cfg.snapshot_path,
            ))
        })
        .await
        .map_err(|e| {
            FallbackQueryError::Unavailable(format!("local engine start task failed: {e}"))
        })?;

        *self.engine.write() = Some(Arc::clone(&started));
        Ok(started)
    }

    /// 当前回退引擎是否配置为可用（即使尚未懒加载启动）。
    pub fn is_available(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// 当前回退引擎是否已经在内存中创建运行（用于严格验证懒加载与互斥释放）。
    pub fn is_active(&self) -> bool {
        self.engine.read().is_some()
    }

    /// 设置持久化快照路径（仅记录配置，绝不触发启动）。
    pub fn set_snapshot_path(&self, snapshot_path: PathBuf) {
        self.config.write().snapshot_path = snapshot_path;
    }

    /// 插件启用状态切换钩子：`false` 立即销毁内存索引与监听器，`true` 保持懒加载。
    pub async fn set_enabled(&self, enabled: bool) {
        let _gate = self.lifecycle_gate.lock().await;
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.stop_active_engine().await;
        }
    }

    /// 立即销毁内存中的本地回退引擎并释放监听句柄（切换回 `Daemon` 时调用）。
    pub async fn deactivate(&self) {
        let _gate = self.lifecycle_gate.lock().await;
        self.stop_active_engine().await;
    }

    /// 应用退出前在有界预算内将脏快照刷盘并停用本地引擎。
    pub async fn shutdown(&self, timeout: Duration) {
        let _gate = self.lifecycle_gate.lock().await;
        self.cancel_active_query();
        let active = self.engine.write().take();
        if let Some(eng) = active {
            let _ = crate::runtime::spawn_blocking(move || {
                let _ = eng.flush_snapshot(timeout);
                drop(eng);
            })
            .await;
        }
    }

    /// 使用 Everything 查询语法执行本地回退检索。
    ///
    /// 参数：`preempt` 为 `true`（UI 通道）时抢占前序在途本地查询并登记为当前活跃查询；
    /// 为 `false`（CLI 只读通道）时不触碰也不取消在途 UI 查询。
    pub async fn query(
        &self,
        raw_query: &str,
        limit: u32,
        sort_mode: SortMode,
        enable_pinyin: bool,
        preempt: bool,
    ) -> Result<FallbackQueryOutput, FallbackQueryError> {
        let eng = self.ensure_started().await?;
        let cancel = Arc::new(AtomicBool::new(false));
        if preempt && let Some(prev) = self.active_cancel.lock().replace(Arc::clone(&cancel)) {
            prev.store(true, Ordering::Release);
        }
        let mut cancel_guard = LocalCancelGuard {
            cancel: Arc::clone(&cancel),
            active_cancel: preempt.then_some(&self.active_cancel),
            armed: true,
        };

        let query_owned = raw_query.to_string();
        let cancel_for_task = Arc::clone(&cancel);
        let res = crate::runtime::spawn_blocking(move || {
            eng.try_query(
                &query_owned,
                limit,
                sort_mode,
                enable_pinyin,
                &cancel_for_task,
            )
        })
        .await;

        cancel_guard.armed = false;
        drop(cancel_guard);

        match res {
            Ok(Ok(response)) => Ok(FallbackQueryOutput { response }),
            Ok(Err(QueryExecError::Parse(err))) => {
                Err(FallbackQueryError::InvalidQuery(err.to_string()))
            }
            Ok(Err(QueryExecError::Cancelled)) => Err(FallbackQueryError::Cancelled),
            Err(join_err) => Err(FallbackQueryError::Unavailable(format!(
                "local query task panicked: {join_err}"
            ))),
        }
    }

    /// 应用设置页中变更后的回退目录与排除目录列表。
    pub async fn update_config(
        &self,
        directories: Vec<String>,
        exclude_dirs: Vec<String>,
    ) -> Result<(), String> {
        let _gate = self.lifecycle_gate.lock().await;
        let new_roots: Vec<PathBuf> = directories.into_iter().map(PathBuf::from).collect();

        let (changed, snapshot_path) = {
            let mut cfg = self.config.write();
            let changed = cfg.roots != new_roots || cfg.excludes != exclude_dirs;
            if changed {
                cfg.roots = new_roots.clone();
                cfg.excludes = exclude_dirs.clone();
            }
            (changed, cfg.snapshot_path.clone())
        };

        if !changed {
            return Ok(());
        }

        // 仅当本地回退引擎已经激活且插件启用时原地重建；从未懒启动时严禁提前初始化。
        if self.engine.read().is_some() && self.enabled.load(Ordering::Acquire) {
            self.stop_active_engine().await;
            let rebuilt = crate::runtime::spawn_blocking(move || {
                Arc::new(LocalIndexEngine::start(
                    new_roots,
                    exclude_dirs,
                    snapshot_path,
                ))
            })
            .await
            .map_err(|e| format!("rebuilding local fallback engine failed: {e}"))?;
            *self.engine.write() = Some(rebuilt);
        }
        Ok(())
    }

    /// 手动触发一次本地目录索引重建，返回设置页诊断载荷。
    pub async fn rebuild_index(
        &self,
        lang: &str,
        i18n: &I18nManager,
    ) -> Result<ActionFeedbackPayload, String> {
        if !self.enabled.load(Ordering::Acquire) {
            return Ok(ActionFeedbackPayload::err(
                i18n.t(lang, "file-search.fallback.disabledSkipped"),
                Vec::new(),
            ));
        }

        let already_active = self.engine.read().as_ref().cloned();
        let eng = match already_active {
            Some(eng) => {
                eng.trigger_rescan();
                eng
            }
            None => self.ensure_started().await.map_err(|e| format!("{e:?}"))?,
        };
        let status = eng.status();
        Ok(ActionFeedbackPayload::ok(
            i18n.t(lang, "file-search.fallback.rebuildTriggered"),
            vec![format!(
                "{}: {} dirs, {} entries",
                i18n.t(lang, "file-search.fallback.label"),
                status.watched_dirs,
                status.total_entries
            )],
        ))
    }

    /// 返回当前本地回退引擎的状态摘要。
    pub async fn status(&self) -> FallbackStatusSummary {
        let Some(eng) = self.engine.read().as_ref().cloned() else {
            return FallbackStatusSummary::default();
        };
        let st = eng.status();
        let note = if st.incomplete {
            "scanning local directories".to_string()
        } else if st.loaded_from_snapshot {
            "loaded from verified disk snapshot and watching live changes".to_string()
        } else {
            "in sync with live directory watcher".to_string()
        };
        FallbackStatusSummary {
            active: true,
            watched_dirs: st.watched_dirs,
            total_entries: st.total_entries,
            incomplete: st.incomplete,
            note,
        }
    }
}

/// 后端当前运行轨道快照（供空查询状态行、设置页状态检查与测试消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendTrack {
    /// 尚未执行过首次探测（确保 `init()` 零阻塞 I/O）。
    Unprobed,
    /// 已连接并通过 Fail-Closed 安全校验与 v1 协议握手的特权守护进程。
    Daemon {
        /// 服务端名称或版本说明（来自 `HandshakeResp::server_name`）。
        server_name: String,
        /// 解析出的守护进程二进制版本号（如 `"1.5.5"`）；非标准服务端名则为 `None`。
        daemon_version: Option<String>,
        /// 守护进程版本是否与主程序不一致（协议仍兼容时不阻断检索，但提示升级服务）。
        version_mismatch: bool,
    },
    /// 处于回退模式（可能是服务未安装/未运行，或因版本不兼容/安全校验失败而降级）。
    Fallback {
        /// 若因协议版本不兼容降级则携带详细说明；否则为 `None`。
        incompatible_reason: Option<String>,
        /// 若因命名管道属主未通过特权 SID 校验则携带安全拒绝原因；否则为 `None`。
        untrusted_reason: Option<String>,
    },
}

/// 单次文件搜索请求的执行结果枚举（由 [`FileSearchBackend::query`] 返回给插件视图投影）。
#[derive(Debug, Clone)]
pub enum BackendQueryOutcome {
    /// 成功拿到结果（来自守护进程或已启用的回退引擎），或已被更新请求在客户端取消。
    Results {
        /// 统一响应载荷。
        resp: QueryResp,
        /// `true` 表示本次查询在完成前已被更新的输入抢占取消（调用方不应覆盖最新结果）。
        cancelled: bool,
    },
    /// 查询语法非法（如无效大小/日期过滤器），由插件渲染提示行而非降级连接。
    InvalidQuery {
        /// 服务端返回的可读语法错误说明。
        message: String,
    },
    /// 当前轨道不可用（如协议不兼容、管道未启动且第 1 阶段未接通本地回退引擎）。
    Unavailable {
        /// 当前轨道快照。
        track: BackendTrack,
    },
}

/// 异步管道流抽象 trait，使生产 Win32 命名管道与测试内存 `DuplexStream` 共用一套异步帧收发逻辑。
pub trait AsyncPipeStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}

impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> AsyncPipeStream for T {}

/// 命名管道连接失败原因分类，用于区分安全拒绝、版本不兼容与服务离线。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectFailure {
    /// 守护进程尚未启动或管道路径暂不可达（如 `NotFound` / `CONNECT_TIMEOUT`）。
    NotAvailable(String),
    /// 命名管道服务端 Owner SID 未通过 Fail-Closed 特权校验（禁止信任或通信）。
    UntrustedOwner(String),
    /// 帧版本头或握手响应与客户端 [`PROTOCOL_VERSION`] 不兼容。
    IncompatibleProtocol(String),
    /// 其他底层连接或初始化错误。
    Other(String),
}

/// 管道连接器抽象（生产实现强制经 [`filesearch_winfs::verify_server_owner_is_privileged`]）。
#[async_trait]
pub trait PipeConnector: Send + Sync {
    /// 建立并核验服务端身份后的异步双向流。
    async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure>;
}

/// 生产级 Windows 命名管道连接器：短超时连接指定管道并强制执行 Fail-Closed Owner SID 白名单校验。
#[cfg(windows)]
pub struct WindowsPipeConnector {
    /// 目标命名管道路径（生产环境固定为 `filesearch_winfs::PIPE_NAME`）。
    pipe_name: String,
}

#[cfg(windows)]
impl WindowsPipeConnector {
    /// 构造默认生产命名管道连接器（`\\.\pipe\hare-fs-v1`）。
    pub fn new() -> Self {
        Self {
            pipe_name: filesearch_winfs::PIPE_NAME.to_string(),
        }
    }

    /// 构造指向指定测试命名管道路径的连接器（仍无条件执行 Fail-Closed Owner SID 校验）。
    #[cfg(test)]
    pub(crate) fn for_pipe(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
        }
    }
}

#[cfg(windows)]
impl Default for WindowsPipeConnector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
#[async_trait]
impl PipeConnector for WindowsPipeConnector {
    async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
        use std::os::windows::io::{AsRawHandle, IntoRawHandle};
        use tokio::net::windows::named_pipe::NamedPipeClient;

        /// Win32 错误码：找不到指定管道（`ERROR_FILE_NOT_FOUND`）。
        const ERROR_FILE_NOT_FOUND: u32 = 2;
        /// Win32 错误码：所有命名管道实例均正忙（`ERROR_PIPE_BUSY`）。
        const ERROR_PIPE_BUSY: u32 = 231;

        let deadline = Instant::now() + PIPE_CONNECT_TIMEOUT;
        let owned = loop {
            match filesearch_winfs::open_hardened_pipe_client_raw(&self.pipe_name) {
                Ok(handle) => break handle,
                Err(e) if e.win32_code() == Some(ERROR_PIPE_BUSY) => {
                    if Instant::now() >= deadline {
                        return Err(ConnectFailure::NotAvailable(format!(
                            "pipe {} busy after {:?}",
                            self.pipe_name, PIPE_CONNECT_TIMEOUT
                        )));
                    }
                    tokio::time::sleep(PIPE_BUSY_POLL_INTERVAL).await;
                }
                Err(e) if e.win32_code() == Some(ERROR_FILE_NOT_FOUND) => {
                    return Err(ConnectFailure::NotAvailable(format!(
                        "pipe {} not found: {e}",
                        self.pipe_name
                    )));
                }
                Err(e) => {
                    return Err(ConnectFailure::Other(format!(
                        "failed to open pipe {}: {e}",
                        self.pipe_name
                    )));
                }
            }
        };

        // Fail-Closed：写入任何协议字节之前必须核验管道服务端 Owner 属于 SYSTEM 或 Administrators。
        if let Err(err) = filesearch_winfs::verify_server_owner_is_privileged(owned.as_raw_handle())
        {
            return Err(ConnectFailure::UntrustedOwner(err.to_string()));
        }

        // SAFETY: `owned` 是由 `open_hardened_pipe_client_raw` 以 `FILE_FLAG_OVERLAPPED`
        // 打开的有效独占命名管道客户端句柄，经 `into_raw_handle()` 完整移交 Tokio `NamedPipeClient` 管理。
        let client =
            unsafe { NamedPipeClient::from_raw_handle(owned.into_raw_handle()) }.map_err(|e| {
                ConnectFailure::Other(format!(
                    "failed to register pipe {} handle with tokio: {e}",
                    self.pipe_name
                ))
            })?;

        Ok(Box::new(client))
    }
}

/// 非 Windows 平台占位管道连接器（始终报告守护进程不可用）。
#[cfg(not(windows))]
pub struct UnsupportedPipeConnector;

#[cfg(not(windows))]
#[async_trait]
impl PipeConnector for UnsupportedPipeConnector {
    async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
        Err(ConnectFailure::NotAvailable(
            "Windows NTFS indexing daemon is only available on Windows".to_string(),
        ))
    }
}

/// 守护进程单条 RPC 请求失败语义。
#[derive(Debug, Clone)]
enum DaemonRpcError {
    /// 查询已被取消。
    Cancelled,
    /// 查询语法非法。
    InvalidQuery(String),
    /// 协议版本不受支持。
    UnsupportedVersion(String),
    /// 管道断开或读写超时。
    BrokenPipe(String),
    /// 其他服务端内部错误。
    RemoteError(String),
}

/// 挂起中的异步请求响应等待表（受短临界区 [`Mutex`] 保护，绝不跨越 `.await` 持锁）。
#[derive(Default)]
struct PendingWaiters {
    /// 在途检索请求：`query_id -> 响应单次通道`。
    queries: HashMap<u64, oneshot::Sender<Result<QueryResp, DaemonRpcError>>>,
    /// 顺序排队的 `StatusReq` 响应单次通道。
    status: VecDeque<oneshot::Sender<Result<StatusResp, DaemonRpcError>>>,
    /// 顺序排队的 `RescanReq` 响应单次通道。
    rescan: VecDeque<oneshot::Sender<Result<RescanResp, DaemonRpcError>>>,
}

impl PendingWaiters {
    /// 在连接关闭、读失败或协议中止时唤醒所有尚在等待的调用方，避免任何请求无限挂起。
    fn fail_all(&mut self, err: &DaemonRpcError) {
        for (_, tx) in self.queries.drain() {
            let _ = tx.send(Err(err.clone()));
        }
        while let Some(tx) = self.status.pop_front() {
            let _ = tx.send(Err(err.clone()));
        }
        while let Some(tx) = self.rescan.pop_front() {
            let _ = tx.send(Err(err.clone()));
        }
    }
}

/// 发送至守护进程管道专用写任务的原子帧写入命令（仅限本模块内部使用）。
///
/// 调用方在投递前已编码完整协议帧，即使调用方 `Future` 被 `AbortOnDrop` 中途取消，
/// 专用写任务仍会完整写完单帧或将连接标记失效，绝不在管道上留下撕裂帧。
struct WriterCommand {
    /// 必须按序写入的前置帧（例如对前序在途查询的 `CancelReq`），不受 `preempt_check` 跳过影响。
    always_frames: Vec<Vec<u8>>,
    /// 主业务请求帧（如 `QueryReq` / `StatusReq` / `RescanReq`）；过期时跳过写入。
    primary_frame: Option<Vec<u8>>,
    /// 可选抢占校验 `(query_id, active_query_id)`：写入主帧前若已被更新查询覆盖则跳过。
    preempt_check: Option<(u64, Arc<AtomicU64>)>,
    /// 可选写完成回执：`Ok(true)` 已写入、`Ok(false)` 因过期跳过、`Err(err)` 写失败/超时。
    done: Option<oneshot::Sender<Result<bool, DaemonRpcError>>>,
}

/// 在途守护进程查询的 RAII 清理守卫（仅限 `DaemonClient::query` 内部使用）。
///
/// 若调用方 `Future` 在收到响应前被丢弃或取消，析构时自动从 `pending.queries` 摘除自身条目，
/// 并在查询已发往服务端且尚未完成时尽力通过非阻塞 `try_send` 追加 `CancelReq(qid)`。
struct QueryWaiterGuard {
    /// 当前查询序号。
    qid: u64,
    /// 共享挂起等待表。
    pending: Arc<Mutex<PendingWaiters>>,
    /// 专用写任务发送端（用于尽力追加取消帧）。
    writer_tx: mpsc::Sender<WriterCommand>,
    /// 查询是否已提交给写任务发往守护进程。
    sent_to_server: bool,
    /// 守卫是否仍处于激活态（收到终态响应或显式清理后置 `false`）。
    active: bool,
}

impl Drop for QueryWaiterGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let removed = self.pending.lock().queries.remove(&self.qid).is_some();
        if self.sent_to_server
            && removed
            && let Ok(cancel_bytes) =
                encode_client_frame(&ClientMessage::Cancel(CancelReq { query_id: self.qid }))
        {
            let _ = self.writer_tx.try_send(WriterCommand {
                always_frames: vec![cancel_bytes],
                primary_frame: None,
                preempt_check: None,
                done: None,
            });
        }
    }
}

/// 已完成安全验证与 v1 握手的双向守护进程 RPC 会话客户端。
///
/// 仅限 [`FileSearchBackend`] 内部持有，通过独立异步读任务路由响应，
/// 全部管道写帧由单一专用异步写任务串行完成以保证取消安全与帧完整性。
struct DaemonClient {
    /// 服务端名称（来自握手响应）。
    server_name: String,
    /// 从 `server_name` 解析出的守护进程版本号（无法解析时为 `None`）。
    daemon_version: Option<String>,
    /// 守护进程与当前客户端版本号是否不一致。
    version_mismatch: bool,
    /// 单次 RPC 等待超时阈值（生产为 [`RPC_REQUEST_TIMEOUT`]，测试可缩短验证超时失效路径）。
    rpc_timeout: Duration,
    /// 专用写任务有界命令通道发送端。
    writer_tx: mpsc::Sender<WriterCommand>,
    /// 挂起中的等待者路由表（短持同步锁）。
    pending: Arc<Mutex<PendingWaiters>>,
    /// 单调递增的请求 `query_id` 发号器。
    next_query_id: AtomicU64,
    /// 当前最新激活的可抢占（UI）查询序号，用于后到 UI 查询向在途前序 UI 查询发送 [`CancelReq`]。
    active_query_id: Arc<AtomicU64>,
    /// 会话是否仍然存活。
    alive: Arc<AtomicBool>,
    /// 后台读取任务中止句柄（在失效或 [`Drop`] 时立即停止读取循环，防止残留异步任务）。
    reader_abort: tokio::task::AbortHandle,
    /// 后台写入任务中止句柄（在失效或 [`Drop`] 时立即停止写入循环，防止残留异步任务）。
    writer_abort: tokio::task::AbortHandle,
}

impl Drop for DaemonClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.reader_abort.abort();
        self.writer_abort.abort();
    }
}

/// 单次管道查询返回态。
enum ClientQueryOutcome {
    /// 守护进程正常返回响应。
    Completed(QueryResp),
    /// 本查询在完成前被取消。
    Cancelled,
}

impl DaemonClient {
    /// 连接并执行 v1 协议握手；握手通过后启动独立的读写异步任务。
    async fn connect(
        connector: &dyn PipeConnector,
        rpc_timeout: Duration,
    ) -> Result<Self, ConnectFailure> {
        let mut stream = connector.connect().await?;
        let mut decoder = FrameDecoder::new();

        let handshake = ClientMessage::Handshake(HandshakeReq {
            client_version: PROTOCOL_VERSION,
            client_name: client_name(),
        });
        let req_bytes = encode_client_frame(&handshake)
            .map_err(|e| ConnectFailure::Other(format!("encode handshake: {e}")))?;

        tokio::time::timeout(PIPE_WRITE_TIMEOUT, async {
            stream.write_all(&req_bytes).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| ConnectFailure::NotAvailable("handshake write timed out".to_string()))?
        .map_err(|e| ConnectFailure::NotAvailable(format!("handshake write failed: {e}")))?;

        let server_name = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            read_handshake_response(&mut stream, &mut decoder),
        )
        .await
        .map_err(|_| ConnectFailure::NotAvailable("handshake timed out".to_string()))??;

        let daemon_version = parse_daemon_version(&server_name);
        let version_mismatch = daemon_version
            .as_deref()
            .is_some_and(|version| version != CLIENT_VERSION);

        let (reader, writer) = tokio::io::split(stream);
        let pending = Arc::new(Mutex::new(PendingWaiters::default()));
        let alive = Arc::new(AtomicBool::new(true));

        let reader_pending = Arc::clone(&pending);
        let reader_alive = Arc::clone(&alive);
        let reader_task = crate::runtime::spawn(async move {
            daemon_reader_loop(reader, decoder, reader_pending, reader_alive).await;
        });
        let reader_abort = reader_task.abort_handle();

        let (writer_tx, writer_rx) = mpsc::channel(WRITER_CHANNEL_CAPACITY);
        let writer_pending = Arc::clone(&pending);
        let writer_alive = Arc::clone(&alive);
        let writer_reader_abort = reader_abort.clone();
        let writer_task = crate::runtime::spawn(async move {
            daemon_writer_loop(
                writer,
                writer_rx,
                writer_pending,
                writer_alive,
                writer_reader_abort,
            )
            .await;
        });
        let writer_abort = writer_task.abort_handle();

        Ok(Self {
            server_name,
            daemon_version,
            version_mismatch,
            rpc_timeout,
            writer_tx,
            pending,
            next_query_id: AtomicU64::new(1),
            active_query_id: Arc::new(AtomicU64::new(0)),
            alive,
            reader_abort,
            writer_abort,
        })
    }

    /// 检查会话读端是否仍处于存活状态。
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// 将会话置为失效、唤醒全部挂起等待者并中止后台读写任务，防止写错或超时后的队列错位。
    fn fail_connection(&self, err: &DaemonRpcError) {
        self.alive.store(false, Ordering::Release);
        self.pending.lock().fail_all(err);
        self.reader_abort.abort();
        self.writer_abort.abort();
    }

    /// 经由专用写任务发送一条完整编码的客户端控制帧。
    async fn write_frame(&self, msg: &ClientMessage) -> Result<(), DaemonRpcError> {
        let bytes =
            encode_client_frame(msg).map_err(|e| DaemonRpcError::RemoteError(e.to_string()))?;
        let (done_tx, done_rx) = oneshot::channel();
        let cmd = WriterCommand {
            always_frames: Vec::new(),
            primary_frame: Some(bytes),
            preempt_check: None,
            done: Some(done_tx),
        };
        tokio::time::timeout(PIPE_WRITE_TIMEOUT, self.writer_tx.send(cmd))
            .await
            .map_err(|_| DaemonRpcError::BrokenPipe("pipe writer queue timed out".to_string()))?
            .map_err(|_| DaemonRpcError::BrokenPipe("daemon writer task closed".to_string()))?;
        match done_rx.await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(DaemonRpcError::BrokenPipe(
                "daemon writer task closed".to_string(),
            )),
        }
    }

    /// 发起一次守护进程查询。
    ///
    /// 参数：`preempt` 为 `true`（UI 通道）时，若已有旧 UI 查询尚在途，先向管道写入 `CancelReq(prev_id)`
    /// 再写新 `QueryReq`；为 `false`（CLI 只读通道）时不修改 `active_query_id`，不取消在途 UI 查询。
    async fn query(
        &self,
        raw_query: &str,
        limit: u32,
        sort_mode: SortMode,
        enable_pinyin: bool,
        preempt: bool,
    ) -> Result<ClientQueryOutcome, DaemonRpcError> {
        if !self.is_alive() {
            return Err(DaemonRpcError::BrokenPipe(
                "daemon connection already closed".to_string(),
            ));
        }

        let qid = self.next_query_id.fetch_add(1, Ordering::Relaxed);
        let prev_id = if preempt {
            self.active_query_id.swap(qid, Ordering::AcqRel)
        } else {
            0
        };
        let (tx, rx) = oneshot::channel();

        // 插入新查询等待通道；仅当 preempt=true 时本地立即移除并唤醒被抢占的旧 UI 查询，
        // 避免旧查询空等服务端回包或误触 RPC 超时拆毁连接。
        let prev_in_flight = {
            let mut guard = self.pending.lock();
            guard.queries.insert(qid, tx);
            if preempt && prev_id != 0 {
                if let Some(prev_tx) = guard.queries.remove(&prev_id) {
                    let _ = prev_tx.send(Err(DaemonRpcError::Cancelled));
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        let mut waiter_guard = QueryWaiterGuard {
            qid,
            pending: Arc::clone(&self.pending),
            writer_tx: self.writer_tx.clone(),
            sent_to_server: false,
            active: true,
        };

        let mut always_frames = Vec::new();
        if prev_in_flight {
            let cancel = ClientMessage::Cancel(CancelReq { query_id: prev_id });
            if let Ok(cancel_bytes) = encode_client_frame(&cancel) {
                always_frames.push(cancel_bytes);
            }
        }

        let req = ClientMessage::Query(QueryReq {
            query_id: qid,
            raw_query: raw_query.to_string(),
            limit: Some(limit),
            sort_mode,
            enable_pinyin,
        });
        let req_bytes = encode_client_frame(&req).map_err(|e| {
            self.pending.lock().queries.remove(&qid);
            waiter_guard.active = false;
            DaemonRpcError::RemoteError(e.to_string())
        })?;

        let (done_tx, done_rx) = oneshot::channel();
        let cmd = WriterCommand {
            always_frames,
            primary_frame: Some(req_bytes),
            preempt_check: preempt.then(|| (qid, Arc::clone(&self.active_query_id))),
            done: Some(done_tx),
        };

        let enqueue_res = tokio::time::timeout(PIPE_WRITE_TIMEOUT, self.writer_tx.send(cmd))
            .await
            .map_err(|_| DaemonRpcError::BrokenPipe("query writer queue timed out".to_string()))
            .and_then(|res| {
                res.map_err(|_| DaemonRpcError::BrokenPipe("daemon writer task closed".to_string()))
            });
        if let Err(e) = enqueue_res {
            waiter_guard.active = false;
            self.fail_connection(&e);
            return Err(e);
        }

        // 已投递给写任务：此后若调用方 Future 被中止，Drop 守卫将摘除 waiter 并尽力追加 CancelReq(qid)。
        waiter_guard.sent_to_server = true;

        match done_rx.await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                // 写任务落盘前已被更新的 UI 查询覆盖，未向服务端发送该 QueryReq。
                waiter_guard.sent_to_server = false;
                waiter_guard.active = false;
                self.pending.lock().queries.remove(&qid);
                return Ok(ClientQueryOutcome::Cancelled);
            }
            Ok(Err(e)) => {
                waiter_guard.sent_to_server = false;
                waiter_guard.active = false;
                return Err(e);
            }
            Err(_) => {
                waiter_guard.sent_to_server = false;
                waiter_guard.active = false;
                let err = DaemonRpcError::BrokenPipe("daemon writer task closed".to_string());
                self.fail_connection(&err);
                return Err(err);
            }
        }

        match tokio::time::timeout(self.rpc_timeout, rx).await {
            Ok(Ok(Ok(resp))) => {
                waiter_guard.active = false;
                Ok(ClientQueryOutcome::Completed(resp))
            }
            Ok(Ok(Err(DaemonRpcError::Cancelled))) => {
                waiter_guard.active = false;
                Ok(ClientQueryOutcome::Cancelled)
            }
            Ok(Ok(Err(e))) => {
                waiter_guard.active = false;
                Err(e)
            }
            Ok(Err(_)) => {
                waiter_guard.active = false;
                Err(DaemonRpcError::BrokenPipe(
                    "daemon response channel closed".to_string(),
                ))
            }
            Err(_) => {
                self.pending.lock().queries.remove(&qid);
                waiter_guard.active = false;
                if preempt && self.active_query_id.load(Ordering::Acquire) != qid {
                    return Ok(ClientQueryOutcome::Cancelled);
                }
                let err = DaemonRpcError::BrokenPipe("daemon query timed out".to_string());
                self.fail_connection(&err);
                Err(err)
            }
        }
    }

    /// 请求所有受管卷状态摘要。
    async fn status(&self) -> Result<StatusResp, DaemonRpcError> {
        if !self.is_alive() {
            return Err(DaemonRpcError::BrokenPipe(
                "daemon connection already closed".to_string(),
            ));
        }
        let (tx, rx) = oneshot::channel();
        {
            self.pending.lock().status.push_back(tx);
        }
        if let Err(e) = self.write_frame(&ClientMessage::Status(StatusReq)).await {
            self.fail_connection(&e);
            return Err(e);
        }
        match tokio::time::timeout(self.rpc_timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(DaemonRpcError::BrokenPipe(
                "status response channel closed".to_string(),
            )),
            Err(_) => {
                let err = DaemonRpcError::BrokenPipe("daemon status request timed out".to_string());
                self.fail_connection(&err);
                Err(err)
            }
        }
    }

    /// 请求守护进程对全部受管卷触发异步重扫。
    async fn rescan(&self) -> Result<RescanResp, DaemonRpcError> {
        if !self.is_alive() {
            return Err(DaemonRpcError::BrokenPipe(
                "daemon connection already closed".to_string(),
            ));
        }
        let (tx, rx) = oneshot::channel();
        {
            self.pending.lock().rescan.push_back(tx);
        }
        if let Err(e) = self
            .write_frame(&ClientMessage::Rescan(RescanReq { volume_key: None }))
            .await
        {
            self.fail_connection(&e);
            return Err(e);
        }
        match tokio::time::timeout(self.rpc_timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(DaemonRpcError::BrokenPipe(
                "rescan response channel closed".to_string(),
            )),
            Err(_) => {
                let err = DaemonRpcError::BrokenPipe("daemon rescan request timed out".to_string());
                self.fail_connection(&err);
                Err(err)
            }
        }
    }
}

/// 读取并校验首个服务端握手响应帧，版本或接受标记不匹配时返回 [`ConnectFailure::IncompatibleProtocol`]。
async fn read_handshake_response(
    stream: &mut Box<dyn AsyncPipeStream>,
    decoder: &mut FrameDecoder,
) -> Result<String, ConnectFailure> {
    let mut buf = vec![0u8; 4096];
    loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| ConnectFailure::NotAvailable(format!("handshake read failed: {e}")))?;
        if n == 0 {
            return Err(ConnectFailure::NotAvailable(
                "daemon closed pipe before completing handshake".to_string(),
            ));
        }
        let frames = match decoder.push_and_drain(&buf[..n]) {
            Ok(frames) => frames,
            Err(ProtoError::UnsupportedVersion { got, expected }) => {
                return Err(ConnectFailure::IncompatibleProtocol(format!(
                    "daemon wire version v{got} does not match client v{expected}"
                )));
            }
            Err(e) => {
                return Err(ConnectFailure::Other(format!(
                    "handshake frame decode error: {e}"
                )));
            }
        };
        if let Some(payload) = frames.into_iter().next() {
            let msg = decode_server_payload(&payload).map_err(|e| {
                ConnectFailure::Other(format!("handshake payload decode error: {e}"))
            })?;
            return match msg {
                ServerMessage::Handshake(resp) => {
                    if !resp.accepted || resp.server_version != PROTOCOL_VERSION {
                        Err(ConnectFailure::IncompatibleProtocol(format!(
                            "daemon '{}' protocol v{} is incompatible with client v{} (accepted={})",
                            resp.server_name, resp.server_version, PROTOCOL_VERSION, resp.accepted
                        )))
                    } else {
                        Ok(resp.server_name)
                    }
                }
                ServerMessage::Error(err) if err.code == ProtoErrorCode::UnsupportedVersion => {
                    Err(ConnectFailure::IncompatibleProtocol(err.message))
                }
                ServerMessage::Error(err) => Err(ConnectFailure::Other(err.message)),
                other => Err(ConnectFailure::Other(format!(
                    "unexpected first frame before handshake: {other:?}"
                ))),
            };
        }
    }
}

/// 在 [`PIPE_WRITE_TIMEOUT`] 预算内将一条完整编码的协议帧写入并刷出管道。
///
/// 参数：`writer` - 管道写入半部；`bytes` - 完整帧字节切片。
/// 返回：写完返回 `Ok(())`；超时或底层 I/O 错误返回 [`DaemonRpcError::BrokenPipe`]。
async fn write_full_frame(
    writer: &mut WriteHalf<Box<dyn AsyncPipeStream>>,
    bytes: &[u8],
) -> Result<(), DaemonRpcError> {
    tokio::time::timeout(PIPE_WRITE_TIMEOUT, async {
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| DaemonRpcError::BrokenPipe("pipe write timed out".to_string()))?
    .map_err(|e| DaemonRpcError::BrokenPipe(format!("pipe write failed: {e}")))
}

/// 守护进程命名管道专用写循环（运行在 `crate::runtime::spawn` 上）：
/// 串行执行预编码协议帧写入，避免调用方 `Future` 被 `AbortOnDrop` 中途取消导致半帧撕裂。
///
/// 参数：`writer` - 管道写入半部；`rx` - 有界写命令通道接收端；`pending` - 挂起等待表；
///       `alive` - 会话存活标志；`reader_abort` - 后台读任务中止句柄。
async fn daemon_writer_loop(
    mut writer: WriteHalf<Box<dyn AsyncPipeStream>>,
    mut rx: mpsc::Receiver<WriterCommand>,
    pending: Arc<Mutex<PendingWaiters>>,
    alive: Arc<AtomicBool>,
    reader_abort: tokio::task::AbortHandle,
) {
    while let Some(cmd) = rx.recv().await {
        for frame in cmd.always_frames {
            if let Err(err) = write_full_frame(&mut writer, &frame).await {
                alive.store(false, Ordering::Release);
                pending.lock().fail_all(&err);
                reader_abort.abort();
                if let Some(done) = cmd.done {
                    let _ = done.send(Err(err));
                }
                return;
            }
        }

        if let Some((qid, active_query_id)) = cmd.preempt_check
            && active_query_id.load(Ordering::Acquire) != qid
        {
            if let Some(done) = cmd.done {
                let _ = done.send(Ok(false));
            }
            continue;
        }

        if let Some(frame) = cmd.primary_frame
            && let Err(err) = write_full_frame(&mut writer, &frame).await
        {
            alive.store(false, Ordering::Release);
            pending.lock().fail_all(&err);
            reader_abort.abort();
            if let Some(done) = cmd.done {
                let _ = done.send(Err(err));
            }
            return;
        }

        if let Some(done) = cmd.done {
            let _ = done.send(Ok(true));
        }
    }
}

/// 异步读取循环（运行在 `crate::runtime::spawn` 上）：解码管道响应帧并按通道路由给等待中的请求。
async fn daemon_reader_loop(
    mut reader: tokio::io::ReadHalf<Box<dyn AsyncPipeStream>>,
    mut decoder: FrameDecoder,
    pending: Arc<Mutex<PendingWaiters>>,
    alive: Arc<AtomicBool>,
) {
    let mut buf = vec![0u8; READ_BUF_BYTES];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) => {
                alive.store(false, Ordering::Release);
                pending
                    .lock()
                    .fail_all(&DaemonRpcError::BrokenPipe("pipe closed by daemon".into()));
                return;
            }
            Ok(n) => n,
            Err(e) => {
                alive.store(false, Ordering::Release);
                pending.lock().fail_all(&DaemonRpcError::BrokenPipe(format!(
                    "pipe read failed: {e}"
                )));
                return;
            }
        };

        let payloads = match decoder.push_and_drain(&buf[..n]) {
            Ok(frames) => frames,
            Err(ProtoError::UnsupportedVersion { got, expected }) => {
                alive.store(false, Ordering::Release);
                pending
                    .lock()
                    .fail_all(&DaemonRpcError::UnsupportedVersion(format!(
                        "daemon wire version v{got} does not match client v{expected}"
                    )));
                return;
            }
            Err(e) => {
                alive.store(false, Ordering::Release);
                pending
                    .lock()
                    .fail_all(&DaemonRpcError::BrokenPipe(format!("frame error: {e}")));
                return;
            }
        };

        for payload in payloads {
            let msg = match decode_server_payload(&payload) {
                Ok(m) => m,
                Err(e) => {
                    debug!(error = %e, "ignoring malformed daemon server payload");
                    continue;
                }
            };

            match msg {
                ServerMessage::Query(resp) => {
                    let tx = pending.lock().queries.remove(&resp.query_id);
                    if let Some(tx) = tx {
                        let _ = tx.send(Ok(resp));
                    }
                }
                ServerMessage::Status(resp) => {
                    let tx = pending.lock().status.pop_front();
                    if let Some(tx) = tx {
                        let _ = tx.send(Ok(resp));
                    }
                }
                ServerMessage::Rescan(resp) => {
                    let tx = pending.lock().rescan.pop_front();
                    if let Some(tx) = tx {
                        let _ = tx.send(Ok(resp));
                    }
                }
                ServerMessage::Error(err) => {
                    if err.code == ProtoErrorCode::UnsupportedVersion {
                        alive.store(false, Ordering::Release);
                        pending
                            .lock()
                            .fail_all(&DaemonRpcError::UnsupportedVersion(err.message));
                        return;
                    }
                    let rpc_err = match err.code {
                        ProtoErrorCode::Cancelled => DaemonRpcError::Cancelled,
                        ProtoErrorCode::InvalidQuery => DaemonRpcError::InvalidQuery(err.message),
                        _ => DaemonRpcError::RemoteError(err.message),
                    };
                    if let Some(qid) = err.query_id {
                        let tx = pending.lock().queries.remove(&qid);
                        if let Some(tx) = tx {
                            let _ = tx.send(Err(rpc_err));
                        }
                    } else {
                        let mut guard = pending.lock();
                        if let Some(tx) = guard.rescan.pop_front() {
                            let _ = tx.send(Err(rpc_err));
                        } else if let Some(tx) = guard.status.pop_front() {
                            let _ = tx.send(Err(rpc_err));
                        }
                    }
                }
                ServerMessage::Handshake(_) => {
                    debug!("unexpected duplicate handshake frame ignored");
                }
            }
        }
    }
}

/// 后端内部轨道与退避计时状态（仅短持有同步锁，绝不跨越 `.await`）。
enum BackendState {
    /// 尚未尝试连接守护进程。
    Unprobed,
    /// 已连接健康守护进程会话。
    Daemon {
        /// 存活客户端会话。
        client: Arc<DaemonClient>,
    },
    /// 处于回退模式。
    Fallback {
        /// 上一次探测时刻（`None` 表示可立即重新探测）。
        last_probe: Option<Instant>,
        /// 最近一次协议版本不兼容原因。
        incompatible_reason: Option<String>,
        /// 最近一次命名管道属主校验拒绝原因。
        untrusted_reason: Option<String>,
    },
}

impl BackendState {
    /// 投影当前状态的公开轨道视图（供诊断与空查询提示使用）。
    fn track(&self) -> BackendTrack {
        match self {
            Self::Unprobed => BackendTrack::Unprobed,
            Self::Daemon { client } => BackendTrack::Daemon {
                server_name: client.server_name.clone(),
                daemon_version: client.daemon_version.clone(),
                version_mismatch: client.version_mismatch,
            },
            Self::Fallback {
                incompatible_reason,
                untrusted_reason,
                ..
            } => BackendTrack::Fallback {
                incompatible_reason: incompatible_reason.clone(),
                untrusted_reason: untrusted_reason.clone(),
            },
        }
    }
}

/// 文件搜索统一后端协调器：管理守护进程 IPC 连接生命周期、安全校验、在途抢占与 Fallback 槽位。
///
/// 由 `FileSearchPlugin` 以 `Arc<FileSearchBackend>` 持有；内部状态分短锁快照与串行探测门控两层，
/// 避免长锁阻塞查询热路径或出现并发重连风暴。
pub struct FileSearchBackend {
    /// 管道连接器（生产为 [`WindowsPipeConnector`]）。
    connector: Arc<dyn PipeConnector>,
    /// 严格懒加载、无特权的本地目录回退引擎（[`LocalFallbackEngine`]）。
    fallback: Arc<LocalFallbackEngine>,
    /// 仅测试使用：强制回退轨道不可用，模拟未启用本地索引时的降级行为。
    #[cfg(test)]
    fallback_unavailable: bool,
    /// 缓存来自配置的回退目录与排除目录列表。
    fallback_config: RwLock<(Vec<String>, Vec<String>)>,
    /// 缓存来自宿主的持久化快照文件路径（`Plugin::init` 通过 `AppCacheDir` 解析写入）。
    fallback_snapshot_path: RwLock<PathBuf>,
    /// 后端当前状态（短锁同步访问）。
    state: Mutex<BackendState>,
    /// 串联管道连接与重连探测，避免多次同时输入触发并发建连。
    probe_gate: tokio::sync::Mutex<()>,
    /// 每次 RPC 请求等待超时时长（默认 [`RPC_REQUEST_TIMEOUT`]，测试可覆盖）。
    rpc_timeout: RwLock<Duration>,
    /// 后端翻译服务，用于渲染结构化诊断反馈。
    i18n: Arc<I18nManager>,
}

/// 构造缺省翻译服务（测试环境直接加载仓库 `locales/`，生产环境回落空字典）。
fn default_backend_i18n() -> Arc<I18nManager> {
    #[cfg(test)]
    {
        I18nManager::load(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales"))
    }
    #[cfg(not(test))]
    {
        I18nManager::empty()
    }
}

impl FileSearchBackend {
    /// 构造默认生产后端（连接 Windows 命名管道并强制校验服务端特权 SID，
    /// 回退引擎采用严格懒加载且无特权的 `filesearch-local`）。
    pub fn new() -> Self {
        Self::with_i18n(default_backend_i18n())
    }

    /// 构造绑定注入 `I18nManager` 的生产后端（供 `InventoryContext` 构造期注入）。
    ///
    /// 参数：`i18n` - 宿主统一翻译管理器。
    pub fn with_i18n(i18n: Arc<I18nManager>) -> Self {
        #[cfg(windows)]
        let connector: Arc<dyn PipeConnector> = Arc::new(WindowsPipeConnector::new());
        #[cfg(not(windows))]
        let connector: Arc<dyn PipeConnector> = Arc::new(UnsupportedPipeConnector);

        Self::with_connector_and_i18n(connector, LocalFallbackEngine::new(PathBuf::new()), i18n)
    }

    /// 构造注入自定义管道连接器与真实 [`LocalFallbackEngine`] 的后端实例（供双轨测试使用）。
    #[cfg(test)]
    pub(crate) fn with_local_fallback_for_test(
        connector: Arc<dyn PipeConnector>,
        snapshot_path: PathBuf,
    ) -> Self {
        Self::with_connector_and_i18n(
            connector,
            LocalFallbackEngine::new(snapshot_path),
            default_backend_i18n(),
        )
    }

    /// 构造注入自定义管道连接器且强制关闭回退轨道的测试后端实例（用于验证不可用降级分支）。
    #[cfg(test)]
    pub(crate) fn with_unavailable_fallback_for_test(connector: Arc<dyn PipeConnector>) -> Self {
        let mut backend = Self::with_connector_and_i18n(
            connector,
            LocalFallbackEngine::new(PathBuf::new()),
            default_backend_i18n(),
        );
        backend.fallback_unavailable = true;
        backend
    }

    /// 内部统一构造器：装配管道连接器、本地回退引擎与翻译管理器。
    fn with_connector_and_i18n(
        connector: Arc<dyn PipeConnector>,
        fallback: LocalFallbackEngine,
        i18n: Arc<I18nManager>,
    ) -> Self {
        Self {
            connector,
            fallback: Arc::new(fallback),
            #[cfg(test)]
            fallback_unavailable: false,
            fallback_config: RwLock::new((Vec::new(), Vec::new())),
            fallback_snapshot_path: RwLock::new(PathBuf::new()),
            state: Mutex::new(BackendState::Unprobed),
            probe_gate: tokio::sync::Mutex::new(()),
            rpc_timeout: RwLock::new(RPC_REQUEST_TIMEOUT),
            i18n,
        }
    }

    /// 返回当前后端绑定的翻译管理器共享引用。
    pub fn i18n(&self) -> &Arc<I18nManager> {
        &self.i18n
    }

    /// 在测试中缩短 RPC 超时时长，确定性验证超时后的会话失效与无错位重连。
    #[cfg(test)]
    pub(crate) fn set_rpc_timeout_for_test(&self, timeout: Duration) {
        *self.rpc_timeout.write() = timeout;
    }

    /// 返回本地回退引擎当前是否已在内存中激活（用于验证严格懒加载与互斥释放）。
    pub fn has_local_engine(&self) -> bool {
        #[cfg(test)]
        if self.fallback_unavailable {
            return false;
        }
        self.fallback.is_active()
    }

    /// 记录本地回退引擎磁盘快照文件路径（仅更新配置，绝不触发启动）。
    pub fn set_fallback_snapshot_path(&self, snapshot_path: PathBuf) {
        *self.fallback_snapshot_path.write() = snapshot_path.clone();
        self.fallback.set_snapshot_path(snapshot_path);
    }

    /// 响应插件启用状态变化（幂等）：禁用时立即释放本地回退引擎与缓存会话，启用时保持懒加载。
    pub async fn on_enabled_changed(&self, enabled: bool) {
        if !enabled {
            let _probe_guard = self.probe_gate.lock().await;
            *self.state.lock() = BackendState::Unprobed;
            self.fallback.set_enabled(false).await;
        } else {
            self.fallback.set_enabled(true).await;
        }
    }

    /// 立即停用并释放本地回退引擎（等同于 `on_enabled_changed(false)`，仅测试调用）。
    #[cfg(test)]
    pub(crate) async fn on_disabled(&self) {
        self.on_enabled_changed(false).await;
    }

    /// 在有界超时预算内刷新脏本地快照并释放前后双轨连接与监听线程。
    pub async fn shutdown(&self, timeout: Duration) {
        *self.state.lock() = BackendState::Unprobed;
        self.fallback.shutdown(timeout).await;
    }

    /// 返回当前状态的非阻塞只读快照（不触发任何连接或网络 I/O）。
    pub fn track_snapshot(&self) -> BackendTrack {
        self.state.lock().track()
    }

    /// 返回当前是否正在运行已注入的本地回退引擎。
    pub fn fallback_engine_available(&self) -> bool {
        #[cfg(test)]
        if self.fallback_unavailable {
            return false;
        }
        self.fallback.is_available()
    }

    /// 在测试中覆盖 `Fallback::last_probe` 时间戳以确定性验证 30 秒退避节流边界。
    #[cfg(test)]
    pub(crate) fn set_fallback_last_probe_for_test(&self, last_probe: Option<Instant>) {
        let mut guard = self.state.lock();
        if let BackendState::Fallback {
            last_probe: slot, ..
        } = &mut *guard
        {
            *slot = last_probe;
        }
    }

    /// 获取存活守护进程会话，或在满足节流条件下尝试探测建立新会话。
    ///
    /// 参数：`bypass_throttle` 为 `true` 时忽略 30 秒退避窗口（用于用户主动点击状态检查/重建索引）。
    async fn acquire_daemon(
        &self,
        bypass_throttle: bool,
    ) -> Result<Arc<DaemonClient>, BackendTrack> {
        {
            let guard = self.state.lock();
            match &*guard {
                BackendState::Daemon { client } if client.is_alive() => {
                    return Ok(Arc::clone(client));
                }
                BackendState::Fallback {
                    last_probe: Some(prev),
                    ..
                } if !bypass_throttle && prev.elapsed() < REPROBE_COOLDOWN => {
                    return Err(guard.track());
                }
                _ => {}
            }
        }

        let _probe_guard = self.probe_gate.lock().await;
        {
            let guard = self.state.lock();
            match &*guard {
                BackendState::Daemon { client } if client.is_alive() => {
                    return Ok(Arc::clone(client));
                }
                BackendState::Fallback {
                    last_probe: Some(prev),
                    ..
                } if !bypass_throttle && prev.elapsed() < REPROBE_COOLDOWN => {
                    return Err(guard.track());
                }
                _ => {}
            }
        }

        let rpc_timeout = *self.rpc_timeout.read();
        match DaemonClient::connect(self.connector.as_ref(), rpc_timeout).await {
            Ok(client) => {
                let client = Arc::new(client);
                if let (Some(ver), true) = (&client.daemon_version, client.version_mismatch) {
                    warn!(
                        server = %client.server_name,
                        daemon_version = %ver,
                        client_version = CLIENT_VERSION,
                        "connected daemon binary version differs from host; upgrade notice will be shown"
                    );
                } else {
                    info!(server = %client.server_name, "connected to privileged filesearch daemon");
                }
                *self.state.lock() = BackendState::Daemon {
                    client: Arc::clone(&client),
                };
                self.fallback.deactivate().await;
                Ok(client)
            }
            Err(failure) => {
                let (incompat, untrusted) = classify_connect_failure(&failure);
                if untrusted.is_some() {
                    warn!(reason = ?untrusted, "filesearch daemon pipe failed owner trust check (Fail-Closed)");
                } else if incompat.is_some() {
                    warn!(reason = ?incompat, "filesearch daemon protocol version mismatch; degrading to fallback");
                } else {
                    debug!(error = ?failure, "filesearch daemon unavailable; using fallback track");
                }
                let next_state = BackendState::Fallback {
                    last_probe: Some(Instant::now()),
                    incompatible_reason: incompat,
                    untrusted_reason: untrusted,
                };
                let track = next_state.track();
                *self.state.lock() = next_state;
                Err(track)
            }
        }
    }

    /// 断线后清理旧会话、等待 150 ms 并尝试重新连接一次。
    async fn reconnect_once_after_broken_pipe(
        &self,
        failed_client: &Arc<DaemonClient>,
    ) -> Result<Arc<DaemonClient>, BackendTrack> {
        {
            let mut guard = self.state.lock();
            if let BackendState::Daemon { client } = &*guard
                && (Arc::ptr_eq(client, failed_client) || !client.is_alive())
            {
                *guard = BackendState::Unprobed;
            }
        }

        tokio::time::sleep(BROKEN_PIPE_RECONNECT_PAUSE).await;
        self.acquire_daemon(true).await
    }

    /// 将后端状态切换至受控节流的 `Fallback` 模式并返回最新轨道视图。
    fn enter_fallback(
        &self,
        incompatible_reason: Option<String>,
        untrusted_reason: Option<String>,
    ) -> BackendTrack {
        let next = BackendState::Fallback {
            last_probe: Some(Instant::now()),
            incompatible_reason,
            untrusted_reason,
        };
        let track = next.track();
        *self.state.lock() = next;
        track
    }

    /// 映射单次守护进程查询结果（不再触发重试的终态处理分支，由首次尝试失败重试后共同复用）。
    async fn finish_daemon_query(
        &self,
        res: Result<ClientQueryOutcome, DaemonRpcError>,
        raw_query: &str,
        limit: u32,
        sort_mode: SortMode,
        enable_pinyin: bool,
        preempt: bool,
    ) -> BackendQueryOutcome {
        match res {
            Ok(ClientQueryOutcome::Completed(resp)) => BackendQueryOutcome::Results {
                resp,
                cancelled: false,
            },
            Ok(ClientQueryOutcome::Cancelled) | Err(DaemonRpcError::Cancelled) => {
                BackendQueryOutcome::Results {
                    resp: QueryResp::default(),
                    cancelled: true,
                }
            }
            Err(DaemonRpcError::InvalidQuery(message)) => {
                BackendQueryOutcome::InvalidQuery { message }
            }
            Err(DaemonRpcError::UnsupportedVersion(reason)) => {
                warn!(reason = %reason, "daemon reported unsupported wire version during query; degrading");
                let track = self.enter_fallback(Some(reason), None);
                self.run_fallback_query(raw_query, limit, sort_mode, enable_pinyin, preempt, track)
                    .await
            }
            Err(retry_err) => {
                debug!(error = ?retry_err, "daemon query failed after retry; entering throttled fallback");
                let track = self.enter_fallback(None, None);
                self.run_fallback_query(raw_query, limit, sort_mode, enable_pinyin, preempt, track)
                    .await
            }
        }
    }

    /// 执行一次文件检索（Daemon 优先；断线暂停 150 ms 重试 1 次；不可达/不兼容时平滑回落 Fallback）。
    ///
    /// 参数：`preempt` 为 `true`（UI 通道）时抢占前序在途 UI 查询；为 `false`（CLI 只读通道）时
    /// 独立执行且不取消任何在途 UI 查询。
    pub async fn query(
        &self,
        raw_query: &str,
        limit: u32,
        sort_mode: SortMode,
        enable_pinyin: bool,
        preempt: bool,
    ) -> BackendQueryOutcome {
        let Ok(client) = self.acquire_daemon(false).await else {
            return self
                .run_fallback_query(
                    raw_query,
                    limit,
                    sort_mode,
                    enable_pinyin,
                    preempt,
                    self.track_snapshot(),
                )
                .await;
        };

        match client
            .query(raw_query, limit, sort_mode, enable_pinyin, preempt)
            .await
        {
            Err(DaemonRpcError::BrokenPipe(reason)) | Err(DaemonRpcError::RemoteError(reason)) => {
                debug!(reason = %reason, "daemon query pipe error; attempting single reconnect after 150ms");
                match self.reconnect_once_after_broken_pipe(&client).await {
                    Ok(retry_client) => {
                        let retry_res = retry_client
                            .query(raw_query, limit, sort_mode, enable_pinyin, preempt)
                            .await;
                        self.finish_daemon_query(
                            retry_res,
                            raw_query,
                            limit,
                            sort_mode,
                            enable_pinyin,
                            preempt,
                        )
                        .await
                    }
                    Err(track) => {
                        self.run_fallback_query(
                            raw_query,
                            limit,
                            sort_mode,
                            enable_pinyin,
                            preempt,
                            track,
                        )
                        .await
                    }
                }
            }
            other => {
                self.finish_daemon_query(other, raw_query, limit, sort_mode, enable_pinyin, preempt)
                    .await
            }
        }
    }

    /// 委托本地回退引擎执行检索；支持 Everything 语法错误与取消传递，且与 `Daemon` 轨道严格互斥。
    async fn run_fallback_query(
        &self,
        raw_query: &str,
        limit: u32,
        sort_mode: SortMode,
        enable_pinyin: bool,
        preempt: bool,
        track: BackendTrack,
    ) -> BackendQueryOutcome {
        let concurrent_daemon = {
            let guard = self.state.lock();
            if let BackendState::Daemon { client } = &*guard {
                client.is_alive().then(|| Arc::clone(client))
            } else {
                None
            }
        };
        if let Some(client) = concurrent_daemon {
            self.fallback.deactivate().await;
            let res = client
                .query(raw_query, limit, sort_mode, enable_pinyin, preempt)
                .await;
            return Box::pin(self.finish_daemon_query(
                res,
                raw_query,
                limit,
                sort_mode,
                enable_pinyin,
                preempt,
            ))
            .await;
        }
        if !self.fallback_engine_available() {
            return BackendQueryOutcome::Unavailable { track };
        }
        let outcome = match self
            .fallback
            .query(raw_query, limit, sort_mode, enable_pinyin, preempt)
            .await
        {
            Ok(output) => BackendQueryOutcome::Results {
                resp: output.response,
                cancelled: false,
            },
            Err(FallbackQueryError::InvalidQuery(message)) => {
                BackendQueryOutcome::InvalidQuery { message }
            }
            Err(FallbackQueryError::Cancelled) => BackendQueryOutcome::Results {
                resp: QueryResp::default(),
                cancelled: true,
            },
            Err(FallbackQueryError::Unavailable(err)) => {
                debug!(error = %err, "fallback engine query failed");
                BackendQueryOutcome::Unavailable { track }
            }
        };
        if matches!(&*self.state.lock(), BackendState::Daemon { .. }) {
            self.fallback.deactivate().await;
        }
        outcome
    }

    /// 主动探测守护进程并返回最新 `(BackendTrack, Option<StatusResp>)`（忽略 30 秒节流，供设置页手动诊断）。
    pub async fn check_status(&self) -> (BackendTrack, Option<StatusResp>) {
        self.check_status_inner(true).await
    }

    /// 获取用于空查询状态展示的守护进程状态（遵循 30 秒退避节流，避免频繁输入卡顿）。
    pub async fn status_for_empty_query(&self) -> (BackendTrack, Option<StatusResp>) {
        self.check_status_inner(false).await
    }

    /// 映射单次状态查询终态结果（版本不匹配与错误降级复用同一分支）。
    fn finish_status_result(
        &self,
        res: Result<StatusResp, DaemonRpcError>,
    ) -> (BackendTrack, Option<StatusResp>) {
        match res {
            Ok(resp) if resp.protocol_version == PROTOCOL_VERSION => {
                (self.track_snapshot(), Some(resp))
            }
            Ok(resp) => {
                let reason = format!(
                    "daemon StatusResp protocol v{} mismatches client v{}",
                    resp.protocol_version, PROTOCOL_VERSION
                );
                (self.enter_fallback(Some(reason), None), None)
            }
            Err(DaemonRpcError::UnsupportedVersion(reason)) => {
                (self.enter_fallback(Some(reason), None), None)
            }
            Err(_) => (self.enter_fallback(None, None), None),
        }
    }

    /// 内部共享状态查询流程：`bypass_throttle` 控制是否忽略 30 秒退避窗口。
    async fn check_status_inner(
        &self,
        bypass_throttle: bool,
    ) -> (BackendTrack, Option<StatusResp>) {
        let Ok(client) = self.acquire_daemon(bypass_throttle).await else {
            return (self.track_snapshot(), None);
        };

        match client.status().await {
            Err(DaemonRpcError::BrokenPipe(_)) | Err(DaemonRpcError::RemoteError(_)) => {
                match self.reconnect_once_after_broken_pipe(&client).await {
                    Ok(retry_client) => self.finish_status_result(retry_client.status().await),
                    Err(track) => (track, None),
                }
            }
            other => self.finish_status_result(other),
        }
    }

    /// 映射单次重扫终态结果（版本不兼容与错误降级复用同一分支）。
    async fn finish_rescan_result(
        &self,
        res: Result<RescanResp, DaemonRpcError>,
        lang: &str,
    ) -> ActionFeedbackPayload {
        match res {
            Ok(resp) => {
                if resp.accepted {
                    ActionFeedbackPayload::ok(
                        self.i18n.t(lang, "file-search.daemon.rescanTriggered"),
                        resp.message.into_iter().collect(),
                    )
                } else {
                    ActionFeedbackPayload::err(
                        self.i18n.t(lang, "file-search.daemon.rescanDeclined"),
                        resp.message.into_iter().collect(),
                    )
                }
            }
            Err(DaemonRpcError::UnsupportedVersion(reason)) => {
                let track = self.enter_fallback(Some(reason), None);
                self.run_fallback_rebuild(lang, Some(track)).await
            }
            Err(_) => {
                let track = self.enter_fallback(None, None);
                self.run_fallback_rebuild(lang, Some(track)).await
            }
        }
    }

    /// 触发全量重扫/索引重建：守护进程可达时发 [`RescanReq`]（仅在断线时重试一次），否则委托 [`LocalFallbackEngine::rebuild_index`]。
    pub async fn rebuild_index(&self, lang: &str) -> ActionFeedbackPayload {
        let Ok(client) = self.acquire_daemon(true).await else {
            let track = self.track_snapshot();
            return self.run_fallback_rebuild(lang, Some(track)).await;
        };

        match client.rescan().await {
            Err(DaemonRpcError::BrokenPipe(_)) | Err(DaemonRpcError::RemoteError(_)) => {
                match self.reconnect_once_after_broken_pipe(&client).await {
                    Ok(retry) => self.finish_rescan_result(retry.rescan().await, lang).await,
                    Err(track) => self.run_fallback_rebuild(lang, Some(track)).await,
                }
            }
            other => self.finish_rescan_result(other, lang).await,
        }
    }

    /// 触发本地回退索引重建，若因守护进程版本不兼容降级则附加原因说明，并在守护进程并发恢复时释放回退引擎。
    async fn run_fallback_rebuild(
        &self,
        lang: &str,
        track: Option<BackendTrack>,
    ) -> ActionFeedbackPayload {
        #[cfg(test)]
        if self.fallback_unavailable {
            let mut payload = ActionFeedbackPayload::err(
                self.i18n.t(lang, "file-search.fallback.engineUnavailable"),
                Vec::new(),
            );
            if let Some(BackendTrack::Fallback {
                incompatible_reason: Some(reason),
                ..
            }) = track
            {
                payload.details.push(reason);
            }
            return payload;
        }
        let res = match self.fallback.rebuild_index(lang, &self.i18n).await {
            Ok(mut payload) => {
                if let Some(BackendTrack::Fallback {
                    incompatible_reason: Some(reason),
                    ..
                }) = track
                {
                    payload.details.push(reason);
                }
                payload
            }
            Err(e) => {
                let err_str = e.to_string();
                ActionFeedbackPayload::err(
                    self.i18n.t_args(
                        lang,
                        "file-search.fallback.rebuildFailed",
                        &[("error", err_str.as_str())],
                    ),
                    Vec::new(),
                )
            }
        };
        if matches!(&*self.state.lock(), BackendState::Daemon { .. }) {
            self.fallback.deactivate().await;
        }
        res
    }

    /// 清除已缓存的守护进程会话并允许下一次调用立即重新探测（用于服务安装或卸载后）。
    pub async fn invalidate_daemon(&self) {
        let _probe_guard = self.probe_gate.lock().await;
        *self.state.lock() = BackendState::Unprobed;
    }

    /// 同步配置中的回退目录与排除目录列表（持久化配置变更后由 `apply_settings` 转发）。
    pub async fn update_fallback_config(
        &self,
        directories: Vec<String>,
        exclude_dirs: Vec<String>,
    ) {
        *self.fallback_config.write() = (directories.clone(), exclude_dirs.clone());
        #[cfg(test)]
        if self.fallback_unavailable {
            return;
        }
        if let Err(e) = self.fallback.update_config(directories, exclude_dirs).await {
            debug!(error = %e, "updating fallback engine config returned error");
        }
        if matches!(&*self.state.lock(), BackendState::Daemon { .. }) {
            self.fallback.deactivate().await;
        }
    }

    /// 返回最近一次从插件配置同步来的回退目录与排除目录快照（供设置页与测试读取）。
    pub fn current_fallback_config(&self) -> (Vec<String>, Vec<String>) {
        self.fallback_config.read().clone()
    }

    /// 获取本地回退引擎的当前状态摘要。
    pub async fn fallback_status(&self) -> FallbackStatusSummary {
        #[cfg(test)]
        if self.fallback_unavailable {
            return FallbackStatusSummary::default();
        }
        self.fallback.status().await
    }
}

impl Default for FileSearchBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// 将连接阶段失败拆分为 `(协议不兼容说明, 安全校验拒绝说明)`，供状态投影展示。
fn classify_connect_failure(failure: &ConnectFailure) -> (Option<String>, Option<String>) {
    match failure {
        ConnectFailure::IncompatibleProtocol(msg) => (Some(msg.clone()), None),
        ConnectFailure::UntrustedOwner(msg) => (None, Some(msg.clone())),
        ConnectFailure::NotAvailable(_) | ConnectFailure::Other(_) => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filesearch_core::proto::{
        HandshakeResp, SearchHit, decode_client_payload, encode_server_frame,
    };
    use std::sync::atomic::AtomicUsize;

    #[cfg(windows)]
    #[tokio::test]
    async fn named_pipe_client_rejects_unprivileged_squatter_pipe_fail_closed() {
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe_name = format!(
            r"\\.\pipe\hare-fs-client-trust-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        );

        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(true);
        let server = opts
            .create(&pipe_name)
            .expect("create local test named pipe");

        let _accept_task = crate::runtime::spawn(async move {
            let _ = server.connect().await;
        });

        let connector = WindowsPipeConnector::for_pipe(&pipe_name);
        let res = connector.connect().await;
        if !filesearch_winfs::is_elevated() {
            assert!(
                matches!(res, Err(ConnectFailure::UntrustedOwner(_))),
                "unelevated test squatter pipe must fail closed with UntrustedOwner"
            );
        }
    }

    #[tokio::test]
    async fn backend_sends_cancel_req_when_newer_query_preempts_inflight_query() {
        /// 测试桩：记录收到取消请求的 `query_id`，用于验证在途抢占取消行为。
        struct PreemptMockConnector {
            /// 服务端已接收并处理的 `CancelReq::query_id` 列表。
            saw_cancel: Arc<Mutex<Vec<u64>>>,
        }

        #[async_trait]
        impl PipeConnector for PreemptMockConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let (client, mut server) = tokio::io::duplex(8192);
                let saw_cancel = Arc::clone(&self.saw_cancel);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 4096];
                    let mut pending_q1: Option<u64> = None;

                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let frames = match decoder.push_and_drain(&buf[..n]) {
                            Ok(f) => f,
                            Err(_) => break,
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: "mock-daemon".to_string(),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(req)) if req.raw_query == "slow" => {
                                    // Deliberately hold q1 response until CancelReq arrives!
                                    pending_q1 = Some(req.query_id);
                                }
                                Ok(ClientMessage::Cancel(cancel)) => {
                                    saw_cancel.lock().push(cancel.query_id);
                                    if pending_q1 == Some(cancel.query_id) {
                                        let err = encode_server_frame(&ServerMessage::Error(
                                            filesearch_core::proto::ErrorResp {
                                                code: ProtoErrorCode::Cancelled,
                                                query_id: Some(cancel.query_id),
                                                message: "cancelled".to_string(),
                                            },
                                        ))
                                        .unwrap();
                                        let _ = server.write_all(&err).await;
                                        pending_q1 = None;
                                    }
                                }
                                Ok(ClientMessage::Query(req)) => {
                                    let resp =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: r"C:\fast.txt".into(),
                                                name: "fast.txt".into(),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 10,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&resp).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let saw_cancel = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(PreemptMockConnector {
                saw_cancel: Arc::clone(&saw_cancel),
            }),
        ));

        let b1 = Arc::clone(&backend);
        let q1_task = crate::runtime::spawn(async move {
            b1.query("slow", 20, SortMode::LauncherRelevance, true, true)
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let q2_outcome = backend
            .query("fast", 20, SortMode::LauncherRelevance, true, true)
            .await;
        match q2_outcome {
            BackendQueryOutcome::Results { resp, cancelled } => {
                assert!(!cancelled);
                assert_eq!(resp.hits.len(), 1);
                assert_eq!(resp.hits[0].name, "fast.txt");
            }
            other => panic!("expected q2 results, got {other:?}"),
        }

        let q1_outcome = q1_task.await.expect("q1 join");
        assert!(matches!(
            q1_outcome,
            BackendQueryOutcome::Results {
                cancelled: true,
                ..
            }
        ));
        assert_eq!(saw_cancel.lock().as_slice(), &[1]);
    }

    #[tokio::test]
    async fn backend_retries_once_after_150ms_on_broken_pipe_and_throttles_fallback_reprobe() {
        /// 测试桩：模拟首次查询断线与全离线节流窗口的连接器（仅限本测试）。
        struct FlakyOnceConnector {
            /// 已触发连接尝试的累计次数。
            attempts: Arc<AtomicUsize>,
            /// 为 `true` 时直接拒绝建连以触发 30 秒退避节流。
            fail_all: Arc<AtomicBool>,
        }

        #[async_trait]
        impl PipeConnector for FlakyOnceConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
                if self.fail_all.load(Ordering::SeqCst) {
                    return Err(ConnectFailure::NotAvailable("offline".to_string()));
                }
                let (client, mut server) = tokio::io::duplex(4096);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("mock-{attempt}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(_)) if attempt == 0 => {
                                    // Simulate daemon idle disconnect / crash right when query arrives.
                                    return;
                                }
                                Ok(ClientMessage::Query(req)) => {
                                    let frame =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: r"C:\recovered.txt".into(),
                                                name: "recovered.txt".into(),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 5,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let fail_all = Arc::new(AtomicBool::new(false));
        let backend =
            FileSearchBackend::with_unavailable_fallback_for_test(Arc::new(FlakyOnceConnector {
                attempts: Arc::clone(&attempts),
                fail_all: Arc::clone(&fail_all),
            }));

        let started = Instant::now();
        let outcome = backend
            .query("recovered", 10, SortMode::LauncherRelevance, true, true)
            .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(135),
            "expected ~150ms reconnect pause, got {elapsed:?}"
        );
        match outcome {
            BackendQueryOutcome::Results { resp, cancelled } => {
                assert!(!cancelled);
                assert_eq!(resp.hits.len(), 1);
                assert_eq!(resp.hits[0].name, "recovered.txt");
            }
            other => panic!("expected retry success, got {other:?}"),
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // Now force transition into throttled Fallback and check 30s throttle prevents immediate re-probing.
        fail_all.store(true, Ordering::SeqCst);
        backend.invalidate_daemon().await;
        let offline = backend
            .query("foo", 10, SortMode::LauncherRelevance, true, true)
            .await;
        assert!(matches!(offline, BackendQueryOutcome::Unavailable { .. }));
        let count_after_first_miss = attempts.load(Ordering::SeqCst);

        // Within 30s throttle window, additional queries must not hammer connect().
        let offline_again = backend
            .query("bar", 10, SortMode::LauncherRelevance, true, true)
            .await;
        assert!(matches!(
            offline_again,
            BackendQueryOutcome::Unavailable { .. }
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), count_after_first_miss);

        // Once 30s has elapsed, next query re-probes.
        fail_all.store(false, Ordering::SeqCst);
        backend.set_fallback_last_probe_for_test(Some(Instant::now() - Duration::from_secs(31)));
        let recovered = backend
            .query(
                "after-cooldown",
                10,
                SortMode::LauncherRelevance,
                true,
                true,
            )
            .await;
        assert!(matches!(recovered, BackendQueryOutcome::Results { .. }));
        assert_eq!(attempts.load(Ordering::SeqCst), count_after_first_miss + 1);
    }

    #[tokio::test]
    async fn wire_header_version_mismatch_marks_daemon_incompatible_without_error() {
        /// 测试桩：发送错误 4 字节线协议版本号帧头以测试版本闸门降级（仅限本测试）。
        struct BadWireVersionConnector;

        #[async_trait]
        impl PipeConnector for BadWireVersionConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let (client, mut server) = tokio::io::duplex(4096);
                crate::runtime::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = server.read(&mut buf).await;
                    // Send a frame whose 4-byte wire protocol version is PROTOCOL_VERSION + 2.
                    let payload = b"bad";
                    let frame_len = (4 + payload.len()) as u32;
                    let bad_version = PROTOCOL_VERSION + 2;
                    let mut raw = Vec::new();
                    raw.extend_from_slice(&frame_len.to_le_bytes());
                    raw.extend_from_slice(&bad_version.to_le_bytes());
                    raw.extend_from_slice(payload);
                    let _ = server.write_all(&raw).await;
                });
                Ok(Box::new(client))
            }
        }

        let backend = FileSearchBackend::with_unavailable_fallback_for_test(Arc::new(
            BadWireVersionConnector,
        ));
        let outcome = backend
            .query("report", 10, SortMode::LauncherRelevance, true, true)
            .await;
        assert!(matches!(
            outcome,
            BackendQueryOutcome::Unavailable {
                track: BackendTrack::Fallback {
                    incompatible_reason: Some(_),
                    untrusted_reason: None,
                }
            }
        ));
    }

    #[tokio::test]
    async fn rebuild_index_does_not_retry_on_unsupported_version_and_preserves_incompatible_reason()
    {
        /// 测试桩：首次重扫即返回 `UnsupportedVersion`，统计连接次数以验证不触发重试。
        struct UnsupportedRescanConnector {
            /// 累计建连次数（应始终为 1，不得触发断线重试）。
            attempts: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl PipeConnector for UnsupportedRescanConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                let (client, mut server) = tokio::io::duplex(4096);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: "hare-fs-daemon 1.5.5".to_string(),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Rescan(_)) => {
                                    let err = encode_server_frame(&ServerMessage::Error(
                                        filesearch_core::proto::ErrorResp {
                                            code: ProtoErrorCode::UnsupportedVersion,
                                            query_id: None,
                                            message: "rescan requires newer protocol".to_string(),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&err).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let backend = FileSearchBackend::with_unavailable_fallback_for_test(Arc::new(
            UnsupportedRescanConnector {
                attempts: Arc::clone(&attempts),
            },
        ));
        let feedback = backend.rebuild_index("en").await;
        assert!(!feedback.success);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(
            feedback
                .details
                .iter()
                .any(|d| d.contains("rescan requires newer protocol")),
            "expected preserved incompatible_reason in details, got: {:?}",
            feedback.details
        );
        assert!(matches!(
            backend.track_snapshot(),
            BackendTrack::Fallback {
                incompatible_reason: Some(ref msg),
                ..
            } if msg.contains("rescan requires newer protocol")
        ));
    }

    #[tokio::test]
    async fn timeout_on_status_invalidates_client_and_reconnects_cleanly_without_desync() {
        /// 测试桩：首次连接对 `StatusReq` 静默挂起触发超时，重连后正常返回新序列 `total_entries = 777`。
        struct TimeoutOnceStatusConnector {
            /// 累计建连次数（第 1 次超时失效，第 2 次建立健康会话）。
            attempts: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl PipeConnector for TimeoutOnceStatusConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
                let (client, mut server) = tokio::io::duplex(4096);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Status(_)) if attempt == 0 => {
                                    // Hold status response silently beyond rpc_timeout, then simulate a late reply.
                                    tokio::time::sleep(Duration::from_millis(120)).await;
                                    let late =
                                        encode_server_frame(&ServerMessage::Status(StatusResp {
                                            protocol_version: PROTOCOL_VERSION,
                                            volumes: Vec::new(),
                                            total_entries: 111,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&late).await;
                                }
                                Ok(ClientMessage::Status(_)) => {
                                    let frame =
                                        encode_server_frame(&ServerMessage::Status(StatusResp {
                                            protocol_version: PROTOCOL_VERSION,
                                            volumes: Vec::new(),
                                            total_entries: 777,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        // 1. Direct DaemonClient timeout test: status/rescan timeouts must invalidate client and clear pending queues.
        {
            let connector = TimeoutOnceStatusConnector {
                attempts: Arc::new(AtomicUsize::new(0)),
            };
            let client = DaemonClient::connect(&connector, Duration::from_millis(40))
                .await
                .expect("handshake ok");
            let res = client.status().await;
            assert!(matches!(res, Err(DaemonRpcError::BrokenPipe(_))));
            assert!(!client.is_alive(), "timeout must mark DaemonClient dead");
            assert!(
                client.pending.lock().status.is_empty(),
                "timeout must clear pending status queue so late replies cannot desync"
            );

            let rescan_connector = TimeoutOnceStatusConnector {
                attempts: Arc::new(AtomicUsize::new(0)),
            };
            let client2 = DaemonClient::connect(&rescan_connector, Duration::from_millis(40))
                .await
                .expect("handshake ok");
            // Timeout when server ignores or stalls rescan: inject a pending rescan waiter alongside status check.
            let (tx, _rx) = oneshot::channel();
            client2.pending.lock().rescan.push_back(tx);
            let _ = client2.status().await;
            assert!(!client2.is_alive());
            assert!(client2.pending.lock().rescan.is_empty());
        }

        // 2. End-to-end backend test: timed-out attempt 0 is invalidated and single retry lands cleanly on attempt 1 (777, not late 111).
        let attempts = Arc::new(AtomicUsize::new(0));
        let backend = FileSearchBackend::with_unavailable_fallback_for_test(Arc::new(
            TimeoutOnceStatusConnector {
                attempts: Arc::clone(&attempts),
            },
        ));
        backend.set_rpc_timeout_for_test(Duration::from_millis(40));

        let (track, status) = backend.check_status().await;
        assert!(matches!(track, BackendTrack::Daemon { .. }));
        assert_eq!(status.expect("recovered status").total_entries, 777);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn daemon_client_query_write_failure_wakes_concurrent_waiters() {
        let (client_stream, server_stream) = tokio::io::duplex(64);
        let (mut srv_read, mut srv_write) = tokio::io::split(server_stream);

        let srv_task = crate::runtime::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let mut buf = [0u8; 512];
            if let Ok(n) = srv_read.read(&mut buf).await
                && let Ok(frames) = decoder.push_and_drain(&buf[..n])
                && let Some(payload) = frames.first()
                && let Ok(ClientMessage::Handshake(_)) = decode_client_payload(payload)
            {
                let frame = encode_server_frame(&ServerMessage::Handshake(HandshakeResp {
                    server_version: PROTOCOL_VERSION,
                    accepted: true,
                    server_name: "hare-fs-daemon 1.5.5".to_string(),
                }))
                .unwrap();
                let _ = srv_write.write_all(&frame).await;
            }
            // Hold srv_write open while dropping srv_read so writer fails on next query without reader EOF yet.
            drop(srv_read);
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(srv_write);
        });

        /// 测试桩：一次性移交预建 `DuplexStream` 的连接器（仅限本测试验证写失败唤醒）。
        struct OneShotDuplexConnector(
            /// 单次消耗的预建管道流占位。
            Mutex<Option<Box<dyn AsyncPipeStream>>>,
        );
        #[async_trait]
        impl PipeConnector for OneShotDuplexConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                self.0
                    .lock()
                    .take()
                    .ok_or_else(|| ConnectFailure::NotAvailable("spent".into()))
            }
        }

        let connector = OneShotDuplexConnector(Mutex::new(Some(Box::new(client_stream))));
        let client = Arc::new(
            DaemonClient::connect(&connector, Duration::from_secs(5))
                .await
                .expect("handshake ok"),
        );

        // Wait until server closes read half.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Register a pending status waiter directly to verify query write failure wakes all concurrent waiters immediately.
        let (waiter_tx, waiter_rx) = oneshot::channel();
        client.pending.lock().status.push_back(waiter_tx);

        let query_res = client
            .query("anything", 10, SortMode::LauncherRelevance, true, true)
            .await;
        assert!(matches!(query_res, Err(DaemonRpcError::BrokenPipe(_))));
        assert!(!client.is_alive());

        let woken = tokio::time::timeout(Duration::from_millis(50), waiter_rx)
            .await
            .expect("concurrent waiter must wake immediately instead of hanging until timeout")
            .expect("waiter channel must receive error");
        assert!(matches!(woken, Err(DaemonRpcError::BrokenPipe(_))));

        let _ = srv_task.await;
    }

    #[tokio::test]
    async fn backend_lazy_inits_fallback_and_drops_it_when_daemon_recovers_or_plugin_disabled() {
        /// 测试桩：可控开关的守护进程连接器，用于在离线与健康 Daemon 之间切换。
        struct ToggleDaemonConnector {
            /// `true` 时握手成功进入 `Mode::Daemon`；`false` 时拒绝建连触发 `Fallback`。
            healthy: Arc<AtomicBool>,
        }

        #[async_trait]
        impl PipeConnector for ToggleDaemonConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                if !self.healthy.load(Ordering::SeqCst) {
                    return Err(ConnectFailure::NotAvailable("daemon offline".to_string()));
                }
                let (client, mut server) = tokio::io::duplex(4096);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Status(_)) => {
                                    let frame =
                                        encode_server_frame(&ServerMessage::Status(StatusResp {
                                            protocol_version: PROTOCOL_VERSION,
                                            volumes: Vec::new(),
                                            total_entries: 1,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(req)) => {
                                    let frame =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: r"C:\daemon_hit.txt".into(),
                                                name: "daemon_hit.txt".into(),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 1,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let temp = tempfile::tempdir().expect("create tempdir");
        let root = temp.path().join("docs");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("fallback_hit.txt"), b"hello").unwrap();
        let snap_path = temp.path().join("cache").join("local.zlfs.zst");

        let healthy = Arc::new(AtomicBool::new(false));
        let backend = FileSearchBackend::with_local_fallback_for_test(
            Arc::new(ToggleDaemonConnector {
                healthy: Arc::clone(&healthy),
            }),
            snap_path,
        );
        backend
            .update_fallback_config(vec![root.to_string_lossy().into_owned()], Vec::new())
            .await;

        // 1. 任何查询之前严格懒加载，绝不初始化本地引擎。
        assert!(
            !backend.has_local_engine(),
            "local engine must remain uninitialized before any query"
        );

        // 2. 守护进程离线时发起查询，懒初始化本地引擎并返回命中结果。
        let outcome = backend
            .query("fallback_hit", 10, SortMode::LauncherRelevance, true, true)
            .await;
        assert!(
            backend.has_local_engine(),
            "local engine must be lazily initialized after fallback query"
        );
        assert!(matches!(outcome, BackendQueryOutcome::Results { .. }));

        // 3. 守护进程恢复并触发主动探测后，立即销毁本地引擎释放内存与监听句柄。
        healthy.store(true, Ordering::SeqCst);
        let (track, _) = backend.check_status().await;
        assert!(matches!(track, BackendTrack::Daemon { .. }));
        assert!(
            !backend.has_local_engine(),
            "local engine must be dropped immediately when Daemon recovers"
        );

        // 4. 再次降级进入回退模式并懒启动，随后禁用插件时立即销毁本地引擎。
        healthy.store(false, Ordering::SeqCst);
        backend.invalidate_daemon().await;
        let _ = backend
            .query("fallback_hit", 10, SortMode::LauncherRelevance, true, true)
            .await;
        assert!(backend.has_local_engine());
        backend.on_disabled().await;
        assert!(
            !backend.has_local_engine(),
            "local engine must be dropped when plugin is disabled"
        );
    }

    #[tokio::test]
    async fn backend_fallback_respects_config_updates_invalid_query_and_30s_reprobe_cutover() {
        /// 测试桩：可控开关的守护进程连接器（仅限本测试验证配置更新与 30s 退避切回）。
        struct SwitchableConnector {
            /// `true` 时握手并返回 Daemon 命中结果。
            healthy: Arc<AtomicBool>,
        }

        #[async_trait]
        impl PipeConnector for SwitchableConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                if !self.healthy.load(Ordering::SeqCst) {
                    return Err(ConnectFailure::NotAvailable("offline".to_string()));
                }
                let (client, mut server) = tokio::io::duplex(4096);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 2048];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(req)) => {
                                    let frame =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: r"C:\from_daemon_after_reprobe.txt".into(),
                                                name: "from_daemon_after_reprobe.txt".into(),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 2,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let temp = tempfile::tempdir().expect("create tempdir");
        let dir_a = temp.path().join("dir_a");
        let dir_b = temp.path().join("dir_b");
        std::fs::create_dir_all(dir_a.join("ignored_sub")).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::write(dir_a.join("alpha.pdf"), b"a").unwrap();
        std::fs::write(dir_a.join("ignored_sub").join("secret.pdf"), b"s").unwrap();
        std::fs::write(dir_b.join("beta.pdf"), b"b").unwrap();

        let healthy = Arc::new(AtomicBool::new(false));
        let backend = FileSearchBackend::with_local_fallback_for_test(
            Arc::new(SwitchableConnector {
                healthy: Arc::clone(&healthy),
            }),
            temp.path().join("cache").join("local.zlfs.zst"),
        );

        // 1. 仅更新配置及执行空查询/状态探测均严禁提前启动本地引擎。
        backend
            .update_fallback_config(
                vec![dir_a.to_string_lossy().into_owned()],
                vec!["ignored_sub".to_string()],
            )
            .await;
        let _ = backend.status_for_empty_query().await;
        let _ = backend.check_status().await;
        assert!(
            !backend.has_local_engine(),
            "config update and status probes must keep local fallback lazy"
        );

        // 2. 首次非空查询激活本地回退引擎，随后等待首轮扫描就绪并核验命中与排除规则。
        let _ = backend
            .query("alpha", 10, SortMode::LauncherRelevance, true, true)
            .await;
        assert!(backend.has_local_engine());
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && backend.fallback_status().await.incomplete {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        match backend
            .query("ext:pdf", 20, SortMode::LauncherRelevance, true, true)
            .await
        {
            BackendQueryOutcome::Results { resp, cancelled } => {
                assert!(!cancelled);
                assert!(resp.hits.iter().any(|h| h.name == "alpha.pdf"));
                assert!(!resp.hits.iter().any(|h| h.name == "secret.pdf"));
                assert!(!resp.hits.iter().any(|h| h.name == "beta.pdf"));
            }
            other => panic!("expected local fallback results, got {other:?}"),
        }

        // 3. 本地回退命中语法错误时返回 InvalidQuery（不误报 Unavailable）。
        assert!(matches!(
            backend
                .query(
                    "size:>notanumber",
                    10,
                    SortMode::LauncherRelevance,
                    true,
                    true
                )
                .await,
            BackendQueryOutcome::InvalidQuery { .. }
        ));

        // 4. 在引擎已激活时变更目录与排除项会原地重建，新目录可立即检出。
        backend
            .update_fallback_config(
                vec![
                    dir_a.to_string_lossy().into_owned(),
                    dir_b.to_string_lossy().into_owned(),
                ],
                Vec::new(),
            )
            .await;
        assert!(backend.has_local_engine());
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && backend.fallback_status().await.incomplete {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        match backend
            .query("beta.pdf", 10, SortMode::LauncherRelevance, true, true)
            .await
        {
            BackendQueryOutcome::Results { resp, .. } => {
                assert!(resp.hits.iter().any(|h| h.name == "beta.pdf"));
            }
            other => panic!("expected beta.pdf after config rebuild, got {other:?}"),
        }

        // 5. 模拟经过 30s 退避冷却后恢复 Daemon 并再次发起普通查询：自动切回 Daemon 且销毁本地引擎。
        healthy.store(true, Ordering::SeqCst);
        backend.set_fallback_last_probe_for_test(Some(Instant::now() - Duration::from_secs(31)));
        match backend
            .query("from_daemon", 10, SortMode::LauncherRelevance, true, true)
            .await
        {
            BackendQueryOutcome::Results { resp, .. } => {
                assert_eq!(resp.hits.len(), 1);
                assert_eq!(resp.hits[0].name, "from_daemon_after_reprobe.txt");
            }
            other => panic!("expected daemon recovery query results, got {other:?}"),
        }
        assert!(
            !backend.has_local_engine(),
            "local engine must be dropped immediately upon 30s re-probe Daemon cutover"
        );

        // 6. 已切回 Daemon（本地引擎未激活）时修改配置，绝不重新激活本地引擎。
        backend
            .update_fallback_config(vec![dir_b.to_string_lossy().into_owned()], Vec::new())
            .await;
        assert!(
            !backend.has_local_engine(),
            "updating config when fallback is inactive must never start local engine"
        );
    }

    #[tokio::test]
    async fn rapid_superseded_queries_cancel_immediately_without_timing_out_or_killing_connection()
    {
        use std::sync::atomic::AtomicUsize;

        /// 模拟慢响应/静默丢弃旧排队查询的服务端，仅对最终查询 `"final"` 与后续 `"after"` 正常回包。
        struct SilentDropSupersededConnector {
            /// 记录建连次数，用于断言旧查询抢占绝不会拆毁健康长连接。
            connect_count: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl PipeConnector for SilentDropSupersededConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                self.connect_count.fetch_add(1, Ordering::SeqCst);
                let (client, mut server) = tokio::io::duplex(16384);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Query(req))
                                    if req.raw_query == "final" || req.raw_query == "after" =>
                                {
                                    let resp =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: format!(r"C:\{}.txt", req.raw_query),
                                                name: format!("{}.txt", req.raw_query),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 5,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&resp).await;
                                }
                                // 故意不对 slow1 / slow2 回包，验证客户端本地立即取消而不空等至 rpc_timeout。
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let connect_count = Arc::new(AtomicUsize::new(0));
        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(SilentDropSupersededConnector {
                connect_count: Arc::clone(&connect_count),
            }),
        ));
        backend.set_rpc_timeout_for_test(Duration::from_millis(250));

        // 先发起 q1（挂起）与 q2（挂起），再发起 q3（快速响应）
        let b1 = Arc::clone(&backend);
        let q1 = crate::runtime::spawn(async move {
            b1.query("slow1", 20, SortMode::LauncherRelevance, true, true)
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let b2 = Arc::clone(&backend);
        let q2 = crate::runtime::spawn(async move {
            b2.query("slow2", 20, SortMode::LauncherRelevance, true, true)
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let q3 = backend
            .query("final", 20, SortMode::LauncherRelevance, true, true)
            .await;
        match q3 {
            BackendQueryOutcome::Results { resp, cancelled } => {
                assert!(!cancelled);
                assert_eq!(resp.hits.len(), 1);
                assert_eq!(resp.hits[0].name, "final.txt");
            }
            other => panic!("expected final hits, got {other:?}"),
        }

        // 被抢占的 q1 / q2 必须在远低于 250ms 的时间内以 Cancelled 立即返回
        let r1 = tokio::time::timeout(Duration::from_millis(100), q1)
            .await
            .expect("q1 must resolve immediately when superseded")
            .expect("q1 task join");
        let r2 = tokio::time::timeout(Duration::from_millis(100), q2)
            .await
            .expect("q2 must resolve immediately when superseded")
            .expect("q2 task join");
        assert!(matches!(
            r1,
            BackendQueryOutcome::Results {
                cancelled: true,
                ..
            }
        ));
        assert!(matches!(
            r2,
            BackendQueryOutcome::Results {
                cancelled: true,
                ..
            }
        ));

        // 等待超过 rpc_timeout 后再发起后续查询，确认旧查询未误杀长连接
        tokio::time::sleep(Duration::from_millis(300)).await;
        match backend
            .query("after", 20, SortMode::LauncherRelevance, true, true)
            .await
        {
            BackendQueryOutcome::Results { resp, cancelled } => {
                assert!(!cancelled);
                assert_eq!(resp.hits[0].name, "after.txt");
            }
            other => panic!("expected after hits on same live pipe, got {other:?}"),
        }
        assert_eq!(
            connect_count.load(Ordering::SeqCst),
            1,
            "superseded queries must never tear down or reconnect the healthy daemon pipe"
        );
    }

    #[tokio::test]
    async fn cli_non_preempt_query_does_not_cancel_inflight_ui_query() {
        /// 测试桩：暂存 UI 慢查询直至收到 CLI 查询后再同时放行双端回包，并记录是否误发取消帧。
        struct ConcurrentUiCliConnector {
            /// 记录服务端收到的所有 `CancelReq::query_id`（应为空）。
            saw_cancel: Arc<Mutex<Vec<u64>>>,
        }

        #[async_trait]
        impl PipeConnector for ConcurrentUiCliConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let (client, mut server) = tokio::io::duplex(8192);
                let saw_cancel = Arc::clone(&self.saw_cancel);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 4096];
                    let mut held_ui: Option<u64> = None;

                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Cancel(cancel)) => {
                                    saw_cancel.lock().push(cancel.query_id);
                                }
                                Ok(ClientMessage::Query(req)) if req.raw_query == "ui-slow" => {
                                    held_ui = Some(req.query_id);
                                }
                                Ok(ClientMessage::Query(req)) if req.raw_query == "cli-read" => {
                                    let cli_resp =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: r"C:\cli.txt".into(),
                                                name: "cli.txt".into(),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 1,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&cli_resp).await;
                                    if let Some(ui_qid) = held_ui.take() {
                                        let ui_resp =
                                            encode_server_frame(&ServerMessage::Query(QueryResp {
                                                query_id: ui_qid,
                                                hits: vec![SearchHit {
                                                    path: r"C:\ui.txt".into(),
                                                    name: "ui.txt".into(),
                                                    ..Default::default()
                                                }],
                                                total_matched: 1,
                                                incomplete: false,
                                                elapsed_us: 2,
                                            }))
                                            .unwrap();
                                        let _ = server.write_all(&ui_resp).await;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let saw_cancel = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(FileSearchBackend::with_unavailable_fallback_for_test(
            Arc::new(ConcurrentUiCliConnector {
                saw_cancel: Arc::clone(&saw_cancel),
            }),
        ));

        let b_ui = Arc::clone(&backend);
        let ui_task = crate::runtime::spawn(async move {
            b_ui.query("ui-slow", 20, SortMode::LauncherRelevance, true, true)
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let cli_outcome = backend
            .query("cli-read", 20, SortMode::LauncherRelevance, true, false)
            .await;
        match cli_outcome {
            BackendQueryOutcome::Results { resp, cancelled } => {
                assert!(!cancelled);
                assert_eq!(resp.hits[0].name, "cli.txt");
            }
            other => panic!("expected CLI results, got {other:?}"),
        }

        let ui_outcome = ui_task.await.expect("ui task join");
        match ui_outcome {
            BackendQueryOutcome::Results { resp, cancelled } => {
                assert!(!cancelled, "CLI 只读查询绝不可取消在途 UI 查询");
                assert_eq!(resp.hits[0].name, "ui.txt");
            }
            other => panic!("expected UI results, got {other:?}"),
        }
        assert!(
            saw_cancel.lock().is_empty(),
            "CLI 非抢占查询不得发送 CancelReq"
        );
    }

    #[tokio::test]
    async fn aborting_inflight_daemon_query_cleans_waiter_sends_cancel_and_preserves_pipe() {
        /// 测试桩：记录收到的取消请求并在后续查询上返回健康结果，验证中止调用方 Future 不会撕裂管道帧。
        struct AbortSafeConnector {
            /// 记录服务端收到的 `CancelReq::query_id`。
            saw_cancel: Arc<Mutex<Vec<u64>>>,
        }

        #[async_trait]
        impl PipeConnector for AbortSafeConnector {
            async fn connect(&self) -> Result<Box<dyn AsyncPipeStream>, ConnectFailure> {
                let (client, mut server) = tokio::io::duplex(8192);
                let saw_cancel = Arc::clone(&self.saw_cancel);
                crate::runtime::spawn(async move {
                    let mut decoder = FrameDecoder::new();
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let Ok(frames) = decoder.push_and_drain(&buf[..n]) else {
                            break;
                        };
                        for payload in frames {
                            match decode_client_payload(&payload) {
                                Ok(ClientMessage::Handshake(_)) => {
                                    let frame = encode_server_frame(&ServerMessage::Handshake(
                                        HandshakeResp {
                                            server_version: PROTOCOL_VERSION,
                                            accepted: true,
                                            server_name: format!("hare-fs-daemon {CLIENT_VERSION}"),
                                        },
                                    ))
                                    .unwrap();
                                    let _ = server.write_all(&frame).await;
                                }
                                Ok(ClientMessage::Cancel(cancel)) => {
                                    saw_cancel.lock().push(cancel.query_id);
                                }
                                Ok(ClientMessage::Query(req)) if req.raw_query == "after-abort" => {
                                    let resp =
                                        encode_server_frame(&ServerMessage::Query(QueryResp {
                                            query_id: req.query_id,
                                            hits: vec![SearchHit {
                                                path: r"C:\intact.txt".into(),
                                                name: "intact.txt".into(),
                                                ..Default::default()
                                            }],
                                            total_matched: 1,
                                            incomplete: false,
                                            elapsed_us: 1,
                                        }))
                                        .unwrap();
                                    let _ = server.write_all(&resp).await;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                Ok(Box::new(client))
            }
        }

        let saw_cancel = Arc::new(Mutex::new(Vec::new()));
        let connector = AbortSafeConnector {
            saw_cancel: Arc::clone(&saw_cancel),
        };
        let client = Arc::new(
            DaemonClient::connect(&connector, Duration::from_secs(5))
                .await
                .expect("handshake ok"),
        );

        let c1 = Arc::clone(&client);
        let aborted_task = crate::runtime::spawn(async move {
            let _ = c1
                .query("hang", 10, SortMode::LauncherRelevance, true, true)
                .await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        aborted_task.abort();
        let _ = aborted_task.await;

        assert!(
            client.pending.lock().queries.is_empty(),
            "中止在途查询后 QueryWaiterGuard 必须立即清理 pending.queries 防止泄漏"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            saw_cancel.lock().as_slice(),
            &[1],
            "QueryWaiterGuard 析构时应尽力向专用写任务投递 CancelReq(1)"
        );
        assert!(client.is_alive(), "中止单次查询后管道长连接必须保持健康");

        let next = client
            .query("after-abort", 10, SortMode::LauncherRelevance, true, true)
            .await
            .expect("后续查询在同一管道上必须正常完成");
        match next {
            ClientQueryOutcome::Completed(resp) => {
                assert_eq!(resp.hits[0].name, "intact.txt");
            }
            ClientQueryOutcome::Cancelled => panic!("unexpected cancellation"),
        }
    }

    #[test]
    fn local_cancel_guard_sets_flag_and_clears_active_slot_on_drop() {
        let active_cancel: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
        let cancel1 = Arc::new(AtomicBool::new(false));
        *active_cancel.lock() = Some(Arc::clone(&cancel1));

        {
            let _guard = LocalCancelGuard {
                cancel: Arc::clone(&cancel1),
                active_cancel: Some(&active_cancel),
                armed: true,
            };
        }
        assert!(
            cancel1.load(Ordering::Acquire),
            "未完成时 Drop 必须置位取消标志"
        );
        assert!(
            active_cancel.lock().is_none(),
            "active_cancel 仍指向自身时 Drop 必须清空槽位"
        );

        // 若 active_cancel 已被更新的查询替换，旧守卫 Drop 不得误清更新查询的槽位
        let cancel2 = Arc::new(AtomicBool::new(false));
        let newer = Arc::new(AtomicBool::new(false));
        *active_cancel.lock() = Some(Arc::clone(&newer));
        {
            let _guard = LocalCancelGuard {
                cancel: Arc::clone(&cancel2),
                active_cancel: Some(&active_cancel),
                armed: true,
            };
        }
        assert!(cancel2.load(Ordering::Acquire));
        assert!(
            active_cancel
                .lock()
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &newer)),
            "旧守卫 Drop 绝不可误清更新查询的 active_cancel"
        );
    }
}
