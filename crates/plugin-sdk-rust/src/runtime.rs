//! 第三方 Rust 插件的 JSON-RPC 运行时。
//!
//! 运行时采用并发异步架构：
//! - `read_task`：唯一 stdin 读取者，用有界 `FrameHeaderParser` 解析 LSP 帧，
//!   路由响应到 `pending`、处理 `$/cancelRequest` 取消在途任务、将请求按热路径/常规池
//!   （各 16 并发信号量上限）以 `tokio::spawn` 并发派发并登记 `AbortHandle`。
//! - `write_task`：唯一原始 stdout 写入者（进程级 fd 1 启动期重定向至 stderr），
//!   将所有出站消息经 `encode_frame_checked` 校验编码为 LSP 帧。
//! - 每个请求任务以 `catch_unwind` 隔离 handler panic，回发结构化 `INTERNAL_ERROR`，
//!   并在 5 秒内累计 ≥3 次 panic 时排空错误帧后触发受控退出。
//!
//! `HostProxy` 通过共享的 `pending` 和 `outbound_tx` 发送 `host/*` 请求，
//! 避免了同步 `BufReader` 造成的死锁问题。

use dashmap::DashMap;
use futures_util::FutureExt;
use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use hare_plugin_api::config::Configurable;
use hare_plugin_api::{
    ActionExecutor, CandidateIndex, CandidateIndexEntry, DataSource, KeywordInjector,
    KeywordOptimizer, Plugin, ScoreBooster, SearchEngine,
};
use hare_plugin_protocol::codec::{
    FrameHeaderParser, MAX_FRAME_SIZE, format_frame_header, summarize_message, summarize_raw,
};
use hare_plugin_protocol::jsonrpc::{Message, RequestId, Response, parse_raw, to_raw};
use hare_plugin_protocol::messages::*;
use hare_plugin_protocol::methods::{cancel as cancel_methods, plugin as plugin_methods};
use hare_plugin_protocol::{JsonRpcError, PROTOCOL_VERSION, ProtocolError, RawValue, codes};

use crate::events;
use crate::host_proxy::{HostProxy, PendingHostCalls};
use crate::logging;
use crate::trace;

use hare_plugin_api::PluginContext;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

// 全局 HostProxy，由 `run_with_io` 初始化。
#[cfg(not(test))]
static HOST_PROXY: OnceLock<Arc<HostProxy>> = OnceLock::new();

// 测试模式下使用 RwLock 隔离不同测试用例的 HostProxy，并配合 TEST_RUNTIME_LOCK 串行运行 `run_with_io`。
#[cfg(test)]
static HOST_PROXY: std::sync::RwLock<Option<Arc<HostProxy>>> = std::sync::RwLock::new(None);

#[cfg(test)]
static TEST_RUNTIME_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

tokio::task_local! {
    /// 局部作用域覆盖的 `HostProxy`（供 `with_host` 与 `PluginApp::builder().with_host_proxy` 并行测试使用）。
    static SCOPED_HOST_PROXY: Arc<HostProxy>;
}

/// 在异步作用域内为 `host()` 绑定局部 `HostProxy`（无全局状态，支持并行单元测试）。
#[cfg(any(test, feature = "mock"))]
pub async fn with_host<F: Future>(proxy: Arc<HostProxy>, fut: F) -> F::Output {
    SCOPED_HOST_PROXY.scope(proxy, fut).await
}

/// SDK 运行时主循环退出原因，供 `PluginApp::run` 与单元测试观测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeExitReason {
    /// 宿主关闭 stdin（EOF）或传输帧异常导致的退出。
    Eof,
    /// 5 秒内发生 ≥3 次 handler panic，已排空错误帧并触发受控退出。
    PanicThresholdExceeded,
}

/// 返回当前运行时的 `HostProxy`。
/// 在 `run()`（或 `with_host` 作用域）之前调用会 panic。
pub fn host() -> Arc<HostProxy> {
    if let Ok(scoped) = SCOPED_HOST_PROXY.try_with(Arc::clone) {
        return scoped;
    }
    #[cfg(not(test))]
    {
        HOST_PROXY
            .get()
            .expect("host() 必须在 run() 之后调用")
            .clone()
    }
    #[cfg(test)]
    {
        HOST_PROXY
            .read()
            .expect("HOST_PROXY lock poisoned")
            .as_ref()
            .expect("host() 必须在 run() 之后调用")
            .clone()
    }
}

type ShutdownFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type ShutdownHook = Box<dyn FnOnce() -> ShutdownFuture + Send>;

/// `PluginAppBuilder::on_shutdown` 回调适配器：同时接受同步闭包 `FnOnce()` 与异步闭包 `FnOnce() -> Future<Output = ()>`。
pub trait IntoShutdownHandler<M> {
    fn into_shutdown_handler(self) -> ShutdownHook;
}

impl<F> IntoShutdownHandler<()> for F
where
    F: FnOnce() + Send + 'static,
{
    fn into_shutdown_handler(self) -> ShutdownHook {
        Box::new(move || {
            self();
            Box::pin(async {})
        })
    }
}

impl<F, Fut> IntoShutdownHandler<(Fut,)> for F
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    fn into_shutdown_handler(self) -> ShutdownHook {
        Box::new(move || Box::pin(self()))
    }
}

/// SDK 组件集合：可选的 `Plugin` 主组件 + 任意个 DataSource / ActionExecutor /
/// SearchEngine / ScoreBooster / KeywordOptimizer / KeywordInjector 组件。
///
/// 与内置插件完全对等：每个组件都是独立的 Configurable（各自的 component_id、
/// schema、设置），进程向宿主声明全部已注册组件（GET_COMPONENTS 返回全部）。
/// 纯组件插件可通过 [`PluginApp::builder()`] 构造，无需编写空 `Plugin` 样板。
pub struct PluginApp {
    /// 可选插件主组件：进程级元数据、触发词、面板查询。
    pub(crate) plugin: Option<Arc<dyn Plugin>>,
    pub(crate) data_sources: Vec<Arc<dyn DataSource>>,
    pub(crate) executors: Vec<Arc<dyn ActionExecutor>>,
    /// 搜索引擎组件（与内置引擎互斥，仅允许一个启用）。
    pub(crate) search_engines: Vec<Arc<dyn SearchEngine>>,
    /// 分数增强器组件（引擎打分后追加修正）。
    pub(crate) score_boosters: Vec<Arc<dyn ScoreBooster>>,
    /// 关键词优化器组件（扩展候选关键词）。
    pub(crate) keyword_optimizers: Vec<Arc<dyn KeywordOptimizer>>,
    /// 关键词注入器组件（基于候选上下文注入关键词）。
    pub(crate) keyword_injectors: Vec<Arc<dyn KeywordInjector>>,
    /// component_id → 组件统一索引（全部组件类别皆入）。
    /// dispatch 按 component_id 以 O(1) 路由组件方法。
    by_id: HashMap<String, ComponentEntry>,
    /// 宿主分片同步的轻量化候选索引缓存（仅限运行时内部读写；不跨 `.await` 持锁）。
    candidate_index: std::sync::Mutex<CandidateIndexCache>,
    /// Tokio 工作线程数（默认 2）。
    worker_threads: usize,
    /// 热路径 / 常规路径各自最大并发数（默认 16）。
    max_concurrency: usize,
    /// 进程停机钩子列表（`plugin/shutdown` 时在组件 `shutdown()` 之后依次执行）。
    on_shutdown: std::sync::Mutex<Vec<ShutdownHook>>,
    /// 测试注入的局部 `HostProxy`（为 `Some` 时在派发作用域内覆盖全局 `host()`）。
    host_proxy: Option<Arc<HostProxy>>,
}

/// [`PluginApp`] 构建器：支持纯组件插件（无主 `Plugin`）、线程数/并发上限配置及 `on_shutdown` 清理钩子。
pub struct PluginAppBuilder {
    app: PluginApp,
    shutdown_hooks: Vec<ShutdownHook>,
}

impl Default for PluginAppBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginAppBuilder {
    /// 创建一个空构建器（默认 `worker_threads = 2`、`max_concurrency = 16`）。
    pub fn new() -> Self {
        Self {
            app: PluginApp::empty(),
            shutdown_hooks: Vec::new(),
        }
    }

    /// 绑定主 `Plugin` 组件（仅允许调用一次；重复调用或与已有组件 ID 冲突将 panic）。
    pub fn with_plugin(mut self, plugin: impl Plugin + 'static) -> Self {
        self.app.insert_plugin(Arc::new(plugin));
        self
    }

    /// 附加 `DataSource` 组件。
    pub fn with_data_source(mut self, ds: impl DataSource + 'static) -> Self {
        self.app.insert_data_source(Arc::new(ds));
        self
    }

    /// 附加 `ActionExecutor` 组件。
    pub fn with_executor(mut self, ex: impl ActionExecutor + 'static) -> Self {
        self.app.insert_executor(Arc::new(ex));
        self
    }

    /// 附加 `SearchEngine` 组件。
    pub fn with_search_engine(mut self, engine: impl SearchEngine + 'static) -> Self {
        self.app.insert_search_engine(Arc::new(engine));
        self
    }

    /// 附加 `ScoreBooster` 组件。
    pub fn with_score_booster(mut self, booster: impl ScoreBooster + 'static) -> Self {
        self.app.insert_score_booster(Arc::new(booster));
        self
    }

    /// 附加 `KeywordOptimizer` 组件。
    pub fn with_keyword_optimizer(mut self, optimizer: impl KeywordOptimizer + 'static) -> Self {
        self.app.insert_keyword_optimizer(Arc::new(optimizer));
        self
    }

    /// 附加 `KeywordInjector` 组件。
    pub fn with_keyword_injector(mut self, injector: impl KeywordInjector + 'static) -> Self {
        self.app.insert_keyword_injector(Arc::new(injector));
        self
    }

    /// 配置 Tokio 运行时工作线程数（最小值钳位为 1，默认 2）。
    pub fn worker_threads(mut self, n: usize) -> Self {
        self.app.worker_threads = n.max(1);
        self
    }

    /// 配置热路径与常规路径各自的最大并发请求数（最小值钳位为 1，默认 16）。
    pub fn max_concurrency(mut self, n: usize) -> Self {
        self.app.max_concurrency = n.max(1);
        self
    }

    /// 注册停机清理钩子（支持同步 `FnOnce()` 或异步 `FnOnce() -> Future<Output = ()>`）。
    pub fn on_shutdown<M>(mut self, handler: impl IntoShutdownHandler<M>) -> Self {
        self.shutdown_hooks.push(handler.into_shutdown_handler());
        self
    }

    /// 注入自定义 `HostProxy`（如 `MockHostProxy::host_proxy()`），在请求派发作用域内隔离 `host()`。
    pub fn with_host_proxy(mut self, proxy: Arc<HostProxy>) -> Self {
        self.app.host_proxy = Some(proxy);
        self
    }

    /// 完成构建并产出 [`PluginApp`]。
    pub fn build(self) -> PluginApp {
        *self
            .app
            .on_shutdown
            .lock()
            .expect("on_shutdown mutex poisoned") = self.shutdown_hooks;
        self.app
    }

    /// 直接构建并运行 JSON-RPC stdio 主循环。
    pub fn run(self) {
        self.build().run();
    }
}

/// SDK 侧分片同步 `CandidateIndex` 的最大分片数上限（防止畸形帧触发超大分配）。
const MAX_SYNC_CHUNKS: usize = 10_000;

/// SDK 端候选索引缓存与分片重组状态。
///
/// 仅限 `runtime.rs` 内使用：保存已提交的不可变 `Arc<CandidateIndex>` 与正在接收的分片缓冲。
#[derive(Default)]
struct CandidateIndexCache {
    /// 最近一次完整接收并生效的候选索引；热路径查询只克隆 `Arc`。
    committed: Option<Arc<CandidateIndex>>,
    /// 正在按分片接收中的更高版本暂存态；`None` 表示当前无未完成分片同步。
    staging: Option<StagingCandidateIndex>,
}

/// 正在重组中的候选索引分片缓冲。
///
/// 仅限 `runtime.rs` 内使用。
struct StagingCandidateIndex {
    /// 目标版本号（严格单调前进）。
    version: u64,
    /// 本次同步声明的总分片数。
    total_chunks: usize,
    /// 已收到的不重复分片计数。
    received_chunks: usize,
    /// 按 `chunk_index` 槽位存放的分片条目列表。
    chunks: Vec<Option<Vec<CandidateIndexEntry>>>,
}

/// 组件索引条目：统一持有各 trait 对象，按需向上转型。
enum ComponentEntry {
    Plugin(Arc<dyn Plugin>),
    DataSource(Arc<dyn DataSource>),
    Executor(Arc<dyn ActionExecutor>),
    /// 搜索引擎组件（与内置引擎互斥，仅允许一个启用）。
    SearchEngine(Arc<dyn SearchEngine>),
    /// 分数增强器组件。
    ScoreBooster(Arc<dyn ScoreBooster>),
    /// 关键词优化器组件。
    KeywordOptimizer(Arc<dyn KeywordOptimizer>),
    /// 关键词注入器组件。
    KeywordInjector(Arc<dyn KeywordInjector>),
}

impl PluginApp {
    fn empty() -> Self {
        Self {
            plugin: None,
            data_sources: Vec::new(),
            executors: Vec::new(),
            search_engines: Vec::new(),
            score_boosters: Vec::new(),
            keyword_optimizers: Vec::new(),
            keyword_injectors: Vec::new(),
            by_id: HashMap::new(),
            candidate_index: std::sync::Mutex::new(CandidateIndexCache::default()),
            worker_threads: 2,
            max_concurrency: CONCURRENCY_PER_POOL,
            on_shutdown: std::sync::Mutex::new(Vec::new()),
            host_proxy: None,
        }
    }

    /// 创建 [`PluginAppBuilder`]，支持构建纯组件插件及配置运行时参数。
    pub fn builder() -> PluginAppBuilder {
        PluginAppBuilder::new()
    }

    /// 以 Plugin 主组件构建应用（便捷入口）。
    pub fn new(plugin: impl Plugin + 'static) -> Self {
        Self::builder().with_plugin(plugin).build()
    }

    fn insert_plugin(&mut self, plugin: Arc<dyn Plugin>) {
        assert!(self.plugin.is_none(), "Plugin 主组件仅允许注册一次");
        let component_id = plugin.component_id().to_string();
        assert!(
            self.by_id
                .insert(component_id, ComponentEntry::Plugin(plugin.clone()))
                .is_none(),
            "Plugin 组件 id 重复：{}",
            plugin.component_id()
        );
        self.plugin = Some(plugin);
    }

    fn insert_data_source(&mut self, ds: Arc<dyn DataSource>) {
        let component_id = ds.component_id().to_string();
        assert!(
            self.by_id
                .insert(component_id, ComponentEntry::DataSource(ds.clone()))
                .is_none(),
            "DataSource 组件 id 重复：{}",
            ds.component_id()
        );
        self.data_sources.push(ds);
    }

    fn insert_executor(&mut self, ex: Arc<dyn ActionExecutor>) {
        let component_id = ex.component_id().to_string();
        assert!(
            self.by_id
                .insert(component_id, ComponentEntry::Executor(ex.clone()))
                .is_none(),
            "ActionExecutor 组件 id 重复：{}",
            ex.component_id()
        );
        self.executors.push(ex);
    }

    fn insert_search_engine(&mut self, engine: Arc<dyn SearchEngine>) {
        let component_id = engine.component_id().to_string();
        assert!(
            self.by_id
                .insert(component_id, ComponentEntry::SearchEngine(engine.clone()))
                .is_none(),
            "SearchEngine 组件 id 重复：{}",
            engine.component_id()
        );
        self.search_engines.push(engine);
    }

    fn insert_score_booster(&mut self, booster: Arc<dyn ScoreBooster>) {
        let component_id = booster.component_id().to_string();
        assert!(
            self.by_id
                .insert(component_id, ComponentEntry::ScoreBooster(booster.clone()))
                .is_none(),
            "ScoreBooster 组件 id 重复：{}",
            booster.component_id()
        );
        self.score_boosters.push(booster);
    }

    fn insert_keyword_optimizer(&mut self, optimizer: Arc<dyn KeywordOptimizer>) {
        let component_id = optimizer.component_id().to_string();
        assert!(
            self.by_id
                .insert(
                    component_id,
                    ComponentEntry::KeywordOptimizer(optimizer.clone()),
                )
                .is_none(),
            "KeywordOptimizer 组件 id 重复：{}",
            optimizer.component_id()
        );
        self.keyword_optimizers.push(optimizer);
    }

    fn insert_keyword_injector(&mut self, injector: Arc<dyn KeywordInjector>) {
        let component_id = injector.component_id().to_string();
        assert!(
            self.by_id
                .insert(
                    component_id,
                    ComponentEntry::KeywordInjector(injector.clone()),
                )
                .is_none(),
            "KeywordInjector 组件 id 重复：{}",
            injector.component_id()
        );
        self.keyword_injectors.push(injector);
    }

    /// 接收并拼装 `plugin/sync_candidates` 单个分片，收齐后原子切换为最新可用索引。
    fn store_candidate_index_chunk(
        &self,
        params: SyncCandidatesParams,
    ) -> Result<(), JsonRpcError> {
        let total_chunks = usize::try_from(params.total_chunks)
            .map_err(|_| JsonRpcError::new(codes::INVALID_PARAMS, "totalChunks overflows usize"))?;
        let chunk_index = usize::try_from(params.chunk_index)
            .map_err(|_| JsonRpcError::new(codes::INVALID_PARAMS, "chunkIndex overflows usize"))?;
        if total_chunks == 0 || total_chunks > MAX_SYNC_CHUNKS || chunk_index >= total_chunks {
            return Err(JsonRpcError::new(
                codes::INVALID_PARAMS,
                format!(
                    "invalid sync_candidates chunk: chunkIndex={chunk_index}, totalChunks={total_chunks}"
                ),
            ));
        }

        let mut guard = self
            .candidate_index
            .lock()
            .expect("candidate_index mutex poisoned");
        if guard
            .committed
            .as_ref()
            .is_some_and(|c| params.version <= c.version)
        {
            return Ok(());
        }
        if guard
            .staging
            .as_ref()
            .is_some_and(|s| params.version < s.version)
        {
            return Ok(());
        }
        if guard
            .staging
            .as_ref()
            .is_none_or(|s| s.version < params.version)
        {
            guard.staging = Some(StagingCandidateIndex {
                version: params.version,
                total_chunks,
                received_chunks: 0,
                chunks: vec![None; total_chunks],
            });
        }

        let staging = guard
            .staging
            .as_mut()
            .expect("staging initialized for params.version");
        if staging.total_chunks != total_chunks {
            return Err(JsonRpcError::new(
                codes::INVALID_PARAMS,
                format!(
                    "mismatched totalChunks for version {}: expected {}, got {}",
                    params.version, staging.total_chunks, total_chunks
                ),
            ));
        }
        if staging.chunks[chunk_index].is_none() {
            staging.received_chunks += 1;
        }
        staging.chunks[chunk_index] = Some(params.entries);

        if staging.received_chunks == staging.total_chunks {
            let completed = guard
                .staging
                .take()
                .expect("completed staging must be present");
            let total_entries: usize = completed
                .chunks
                .iter()
                .map(|c| c.as_ref().map_or(0, Vec::len))
                .sum();
            let mut entries = Vec::with_capacity(total_entries);
            for chunk in completed.chunks.into_iter().flatten() {
                entries.extend(chunk);
            }
            guard.committed = Some(Arc::new(CandidateIndex {
                version: completed.version,
                entries,
            }));
        }
        Ok(())
    }

    /// 取出与 `expected_version` 匹配的已同步 `CandidateIndex`；未同步或版本过期返回 `CACHE_VERSION_MISMATCH`。
    fn get_candidate_index(
        &self,
        expected_version: u64,
    ) -> Result<Arc<CandidateIndex>, JsonRpcError> {
        let guard = self
            .candidate_index
            .lock()
            .expect("candidate_index mutex poisoned");
        match guard.committed.as_ref() {
            Some(index) if index.version == expected_version => Ok(Arc::clone(index)),
            Some(index) => Err(JsonRpcError::new(
                codes::CACHE_VERSION_MISMATCH,
                format!(
                    "candidate index version mismatch: cached={}, requested={}",
                    index.version, expected_version
                ),
            )),
            None => Err(JsonRpcError::new(
                codes::CACHE_VERSION_MISMATCH,
                format!(
                    "candidate index not synced yet: requested={}",
                    expected_version
                ),
            )),
        }
    }

    /// 附加 DataSource 组件（候选采集；与内置数据源完全对等）。
    /// 组件 id 重复属于插件编码错误，直接 panic 暴露。
    pub fn with_data_source(mut self, ds: impl DataSource + 'static) -> Self {
        self.insert_data_source(Arc::new(ds));
        self
    }

    /// 附加 ActionExecutor 组件（候选执行；与内置执行器完全对等）。
    /// 组件 id 重复属于插件编码错误，直接 panic 暴露。
    pub fn with_executor(mut self, ex: impl ActionExecutor + 'static) -> Self {
        self.insert_executor(Arc::new(ex));
        self
    }
    /// 附加 SearchEngine 组件（搜索打分；与内置搜索引擎完全对等）。
    /// 组件 id 重复属于插件编码错误，直接 panic 暴露。
    pub fn with_search_engine(mut self, engine: impl SearchEngine + 'static) -> Self {
        self.insert_search_engine(Arc::new(engine));
        self
    }

    /// 附加 ScoreBooster 组件（分数增强；与内置分数增强器完全对等）。
    /// 组件 id 重复属于插件编码错误，直接 panic 暴露。
    pub fn with_score_booster(mut self, booster: impl ScoreBooster + 'static) -> Self {
        self.insert_score_booster(Arc::new(booster));
        self
    }

    /// 附加 KeywordOptimizer 组件（关键词扩展；与内置优化器完全对等）。
    /// 组件 id 重复属于插件编码错误，直接 panic 暴露。
    pub fn with_keyword_optimizer(mut self, optimizer: impl KeywordOptimizer + 'static) -> Self {
        self.insert_keyword_optimizer(Arc::new(optimizer));
        self
    }

    /// 附加 KeywordInjector 组件（基于候选上下文注入关键词；与内置注入器完全对等）。
    /// 组件 id 重复属于插件编码错误，直接 panic 暴露。
    pub fn with_keyword_injector(mut self, injector: impl KeywordInjector + 'static) -> Self {
        self.insert_keyword_injector(Arc::new(injector));
        self
    }

    /// 运行 JSON-RPC stdio 循环（阻塞当前线程直到进程退出）。
    pub fn run(self) {
        let protocol_stdout = redirect_stdout_to_stderr();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(self.worker_threads)
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");

        let log_rx = logging::init_logging();
        let exit_reason = rt.block_on(async move {
            let stdin = BufReader::new(tokio::io::stdin());
            match protocol_stdout {
                Some(file) => {
                    run_with_io_internal(
                        Arc::new(self),
                        stdin,
                        tokio::fs::File::from_std(file),
                        Some(log_rx),
                    )
                    .await
                }
                None => {
                    run_with_io_internal(Arc::new(self), stdin, tokio::io::stdout(), Some(log_rx))
                        .await
                }
            }
        });
        rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
        if exit_reason == RuntimeExitReason::PanicThresholdExceeded {
            std::process::exit(1);
        }
    }
}

/// 热路径与常规路径各自的并发信号量上限。
const CONCURRENCY_PER_POOL: usize = 16;
/// handler panic 自愈时间窗口（秒）。
const PANIC_WINDOW: Duration = Duration::from_secs(5);
/// 时间窗口内触发受控退出的 panic 次数阈值。
const PANIC_THRESHOLD: usize = 3;
/// EOF 或受控退出时等待 `write_handle` 排空出站消息的最长时限。
const WRITE_DRAIN_TIMEOUT: Duration = Duration::from_millis(1500);
/// stdin EOF 后等待已被唤醒的在途任务（如正在失败的 `host()` 调用）收尾的宽限期。
const EOF_IN_FLIGHT_GRACE: Duration = Duration::from_millis(50);
/// `PluginApp::run` 关闭 Tokio 运行时的最大等待时间，避免阻塞 stdin 读取线程卡死退出。
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// 从标准输出复制协议专用写端并将进程级 fd 1 / `STD_OUTPUT_HANDLE` 重定向至 stderr。
///
/// 作用：防止插件自身或第三方库向 stdout 打印的杂音破坏 JSON-RPC 帧流。
/// 返回：包装原始 stdout 句柄的 `File`（若当前进程无可用标准输出句柄则返回 `None`）。
#[cfg(windows)]
fn redirect_stdout_to_stderr() -> Option<std::fs::File> {
    use std::io::Write;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: 声明 Windows CRT 标准导出的 `_dup2` 与 `fflush`，签名与 UCRT ABI 一致。
    unsafe extern "C" {
        fn _dup2(src: core::ffi::c_int, dst: core::ffi::c_int) -> core::ffi::c_int;
        fn fflush(stream: *mut core::ffi::c_void) -> core::ffi::c_int;
    }

    let _ = std::io::stdout().flush();
    // SAFETY: 传入 NULL 刷新全部 C 标准输出流，在重定向 fd 1 前无缓冲区残留。
    unsafe {
        let _ = fflush(std::ptr::null_mut());
    }

    // SAFETY: GetStdHandle 查询当前进程标准输出句柄，后续已校验非空且非 INVALID_HANDLE_VALUE。
    let orig_stdout: HANDLE = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if orig_stdout.is_null() || orig_stdout == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut dup_stdout: HANDLE = std::ptr::null_mut();
    // SAFETY: 在当前进程内复制 orig_stdout，设 bInheritHandle=0 避免插件派生子进程继承协议管道。
    let dup_ok = unsafe {
        let current_proc = GetCurrentProcess();
        DuplicateHandle(
            current_proc,
            orig_stdout,
            current_proc,
            &mut dup_stdout,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if dup_ok == 0 || dup_stdout.is_null() || dup_stdout == INVALID_HANDLE_VALUE {
        return None;
    }

    // SAFETY: 若 stderr 句柄有效，先重设 Win32 STD_OUTPUT_HANDLE 再以 _dup2(2, 1) 同步 CRT fd 1。
    unsafe {
        let stderr_handle: HANDLE = GetStdHandle(STD_ERROR_HANDLE);
        if !stderr_handle.is_null() && stderr_handle != INVALID_HANDLE_VALUE {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, stderr_handle);
            let _ = _dup2(2, 1);
        }
    }

    // SAFETY: dup_stdout 是刚经 DuplicateHandle 独立复制的有效句柄，所有权唯一移交给 File。
    Some(unsafe { std::fs::File::from_raw_handle(dup_stdout as RawHandle) })
}

/// 从标准输出复制协议专用写端并将进程级 fd 1 重定向至 stderr。
///
/// 作用：防止插件自身或第三方库向 stdout 打印的杂音破坏 JSON-RPC 帧流。
/// 返回：包装原始 stdout 文件描述符的 `File`（`dup` 失败时返回 `None`）。
#[cfg(unix)]
fn redirect_stdout_to_stderr() -> Option<std::fs::File> {
    use std::io::Write;
    use std::os::unix::io::FromRawFd;

    let _ = std::io::stdout().flush();
    // SAFETY: fflush(NULL) 刷新 C 标准输出流；dup 复制 STDOUT_FILENO 供协议独占写出。
    let dup_fd = unsafe {
        let _ = libc::fflush(std::ptr::null_mut());
        libc::dup(libc::STDOUT_FILENO)
    };
    if dup_fd < 0 {
        return None;
    }

    // SAFETY: 为协议专用写端设置 FD_CLOEXEC，防止插件派生的子进程继承协议管道。
    unsafe {
        let _ = libc::fcntl(dup_fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }

    loop {
        // SAFETY: 将 fd 1 重定向到 fd 2（stderr），遇 EINTR 自动重试。
        let rc = unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) };
        if rc >= 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }

    // SAFETY: dup_fd 由 libc::dup 新分配，所有权唯一移交给 File。
    Some(unsafe { std::fs::File::from_raw_fd(dup_fd) })
}

#[cfg(not(any(windows, unix)))]
fn redirect_stdout_to_stderr() -> Option<std::fs::File> {
    None
}

/// 使用给定的 Plugin 实现运行 JSON-RPC stdio 循环。
/// 等价于 `PluginApp::new(plugin).run()`。
pub fn run(plugin: impl Plugin + 'static) {
    PluginApp::new(plugin).run()
}

/// 追踪最近 5 秒窗口内的 handler panic 次数；达到 3 次时触发受控退出令牌。
struct PanicTracker {
    timestamps: std::sync::Mutex<VecDeque<Instant>>,
    exit_token: CancellationToken,
}

impl PanicTracker {
    fn new() -> Self {
        Self {
            timestamps: std::sync::Mutex::new(VecDeque::with_capacity(PANIC_THRESHOLD)),
            exit_token: CancellationToken::new(),
        }
    }

    /// 记录一次 panic（使用当前时间）；若最近 5 秒内累计 ≥ 3 次则立即触发 `exit_token`。
    fn record_panic(&self) {
        self.record_panic_at(Instant::now());
    }

    /// 记录指定时刻的 panic；若最近 5 秒窗口内累计 ≥ 3 次则立即触发 `exit_token` 并返回 `true`。
    fn record_panic_at(&self, now: Instant) -> bool {
        let mut guard = self
            .timestamps
            .lock()
            .expect("panic tracker mutex poisoned");
        while let Some(&front) = guard.front() {
            if now.duration_since(front) > PANIC_WINDOW {
                guard.pop_front();
            } else {
                break;
            }
        }
        guard.push_back(now);
        let should_exit = guard.len() >= PANIC_THRESHOLD;
        drop(guard);
        if should_exit {
            tracing::error!(
                "最近 {} 秒内连续发生 ≥{} 次 handler panic，触发受控退出",
                PANIC_WINDOW.as_secs(),
                PANIC_THRESHOLD
            );
            self.exit_token.cancel();
        }
        should_exit
    }
}

/// 读任务退出清理守卫：无论 `read_task` 因 EOF、帧错误还是异常退出，
/// 立即标记 `HostProxy` 关闭并向所有在途 `pending` 回发 `transport closed`。
struct SdkReadGuard {
    host_proxy: Arc<HostProxy>,
    pending: Arc<PendingHostCalls>,
}

impl Drop for SdkReadGuard {
    fn drop(&mut self) {
        fail_all_pending(&self.host_proxy, &self.pending);
    }
}

/// 在途请求清理守卫：任务完成、被 `$/cancelRequest` 中止或关停取消时从 `in_flight` 移除并通知空置。
struct InFlightCleanup {
    in_flight: Arc<DashMap<RequestId, tokio::task::AbortHandle>>,
    in_flight_empty: Arc<Notify>,
    id: RequestId,
}

impl Drop for InFlightCleanup {
    fn drop(&mut self) {
        self.in_flight.remove(&self.id);
        if self.in_flight.is_empty() {
            self.in_flight_empty.notify_waiters();
        }
    }
}

#[cfg(test)]
struct TestHostProxyGuard;

#[cfg(test)]
impl Drop for TestHostProxyGuard {
    fn drop(&mut self) {
        *HOST_PROXY.write().expect("HOST_PROXY lock poisoned") = None;
    }
}

/// 立即标记传输关闭并失败全部在途 `host/*` 请求，避免任何调用方在 EOF 后继续挂起。
fn fail_all_pending(host_proxy: &HostProxy, pending: &PendingHostCalls) {
    host_proxy.mark_closed();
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

/// 判断请求方法是否属于必须与慢请求隔离的热路径方法。
fn is_hot_path_method(method: &str) -> bool {
    matches!(
        method,
        plugin_methods::MATCH_CANDIDATE
            | plugin_methods::MATCH_QUERY
            | plugin_methods::INTERACTION_POLICY
            | plugin_methods::CALCULATE_SCORES
            | plugin_methods::BOOSTER_BOOST
    )
}

/// 从 `catch_unwind` 捕获的任意载荷中提取可读 panic 信息。
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// 将单条 JSON-RPC 响应消息序列化并校验 `MAX_FRAME_SIZE` 后投入出站通道；
/// 序列化失败或超过单帧上限时回落为紧凑的结构化 `INTERNAL_ERROR`，避免宿主端挂起等待超时。
async fn send_response(outbound_tx: &mpsc::Sender<Vec<u8>>, response: Response) {
    let id = response.id.clone();
    let msg = Message::Response(response);
    let payload = match serde_json::to_vec(&msg) {
        Ok(p) if p.len() <= MAX_FRAME_SIZE => p,
        Ok(p) => {
            tracing::error!(
                "插件响应超过单帧上限，改发紧凑 INTERNAL_ERROR (id={}, {} bytes > {} bytes)",
                id,
                p.len(),
                MAX_FRAME_SIZE
            );
            let fallback = Message::Response(Response::err(
                id,
                JsonRpcError::new(
                    codes::INTERNAL_ERROR,
                    format!(
                        "plugin response exceeds max frame size: {} > {} bytes",
                        p.len(),
                        MAX_FRAME_SIZE
                    ),
                ),
            ));
            let Ok(bytes) = serde_json::to_vec(&fallback) else {
                return;
            };
            bytes
        }
        Err(e) => {
            tracing::error!("序列化响应失败 (id={}): {}", id, e);
            let fallback = Message::Response(Response::err(
                id,
                JsonRpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("serialize response failed: {e}"),
                ),
            ));
            let Ok(bytes) = serde_json::to_vec(&fallback) else {
                return;
            };
            bytes
        }
    };
    if outbound_tx.send(payload).await.is_err() {
        tracing::warn!("dispatch 发送响应失败（outbound channel 关闭）");
    }
}

/// 非阻塞回发 JSON-RPC 错误（用于信号量饱和时立即拒绝请求而不阻塞 `read_task`）。
fn send_error_nonblocking(outbound_tx: &mpsc::Sender<Vec<u8>>, id: RequestId, error: JsonRpcError) {
    let msg = Message::Response(Response::err(id.clone(), error));
    let Ok(payload) = serde_json::to_vec(&msg) else {
        tracing::error!("序列化并发超限错误响应失败 (id={})", id);
        return;
    };
    if let Err(e) = outbound_tx.try_send(payload) {
        tracing::warn!("非阻塞回发 busy 错误失败 (id={}): {}", id, e);
    }
}

/// 写出并刷新单条已校验长度上限的 LSP 帧（零 payload 拷贝与零重复 JSON 解析）；写端出错返回 `false`。
async fn write_one_frame<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> bool {
    if payload.len() > MAX_FRAME_SIZE {
        tracing::error!(
            "出站帧超过长度上限，已拒绝写出 ({} bytes > {} bytes)",
            payload.len(),
            MAX_FRAME_SIZE
        );
        return true;
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!("发送出站协议帧 ({} bytes)", payload.len());
    }
    let mut header_buf = [0u8; 64];
    let header_len = format_frame_header(payload.len(), &mut header_buf);
    if writer.write_all(&header_buf[..header_len]).await.is_err() {
        return false;
    }
    if writer.write_all(payload).await.is_err() {
        return false;
    }
    writer.flush().await.is_ok()
}

/// 等待在途请求表清空（配合 `Notify` 防止丢唤醒）。
async fn wait_for_in_flight_empty(
    in_flight: &DashMap<RequestId, tokio::task::AbortHandle>,
    notify: &Notify,
) {
    loop {
        let notified = notify.notified();
        if in_flight.is_empty() {
            return;
        }
        notified.await;
    }
}

/// 运行 SDK 异步主循环（可注入自定义 I/O 流，供测试验证并发、panic 自愈、取消与 EOF 退出）。
#[cfg(test)]
pub(crate) async fn run_with_io<R, W>(
    app: Arc<PluginApp>,
    reader: R,
    writer: W,
) -> RuntimeExitReason
where
    R: tokio::io::AsyncBufRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    run_with_io_internal(app, reader, writer, None).await
}

async fn run_with_io_internal<R, W>(
    app: Arc<PluginApp>,
    reader: R,
    writer: W,
    log_rx: Option<mpsc::Receiver<logging::LogEntry>>,
) -> RuntimeExitReason
where
    R: tokio::io::AsyncBufRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    #[cfg(test)]
    let _test_guard = if app.host_proxy.is_none() {
        Some(
            TEST_RUNTIME_LOCK
                .get_or_init(|| tokio::sync::Mutex::new(()))
                .lock()
                .await,
        )
    } else {
        None
    };

    // 通道
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Vec<u8>>(256);
    let pending: Arc<PendingHostCalls> = Arc::new(DashMap::new());
    // 创建或复用注入的 HostProxy。
    let uses_injected_proxy = app.host_proxy.is_some();
    let host_proxy = app
        .host_proxy
        .clone()
        .unwrap_or_else(|| Arc::new(HostProxy::new(pending.clone(), outbound_tx.clone())));
    #[cfg(not(test))]
    if !uses_injected_proxy {
        let _ = HOST_PROXY.set(host_proxy.clone());
    }
    #[cfg(test)]
    if !uses_injected_proxy {
        *HOST_PROXY.write().expect("HOST_PROXY lock poisoned") = Some(host_proxy.clone());
    }
    #[cfg(test)]
    let _host_proxy_reset = (!uses_injected_proxy).then(|| TestHostProxyGuard);

    let hp_for_logs = host_proxy.clone();

    // --- 日志转发后台任务：将 WARN/ERROR 非阻塞转发到宿主 ---
    let log_handle = log_rx.map(|mut rx| {
        tokio::spawn(async move {
            while let Some(entry) = rx.recv().await {
                hp_for_logs.log_no_wait(&entry.level, &entry.message);
            }
        })
    });

    // 双池并发信号量、在途请求表与关闭/panic 控制信号
    let max_concurrency = app.max_concurrency.max(1);
    let hot_sem = Arc::new(Semaphore::new(max_concurrency));
    let normal_sem = Arc::new(Semaphore::new(max_concurrency));
    let in_flight: Arc<DashMap<RequestId, tokio::task::AbortHandle>> = Arc::new(DashMap::new());
    let in_flight_empty = Arc::new(Notify::new());
    let shutdown_token = CancellationToken::new();
    let write_shutdown = CancellationToken::new();
    let panic_tracker = Arc::new(PanicTracker::new());
    let shutdown_rpc_started = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // --- 写任务：outbound_rx → stdout，退出前排空缓冲 ---
    let write_shutdown_w = write_shutdown.clone();
    let mut write_handle = tokio::spawn(async move {
        let mut writer = tokio::io::BufWriter::new(writer);
        loop {
            tokio::select! {
                biased;
                maybe_payload = outbound_rx.recv() => {
                    match maybe_payload {
                        Some(payload) => {
                            if !write_one_frame(&mut writer, &payload).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = write_shutdown_w.cancelled() => {
                    while let Ok(payload) = outbound_rx.try_recv() {
                        if !write_one_frame(&mut writer, &payload).await {
                            break;
                        }
                    }
                    let _ = writer.flush().await;
                    break;
                }
            }
        }
    });

    // --- 读任务：stdin → 路由响应 / 通知 / `$/cancelRequest` / 双池并发派发 ---
    let pending_r = pending.clone();
    let host_proxy_r = host_proxy.clone();
    let host_proxy_evt = uses_injected_proxy.then(|| host_proxy.clone());
    let app_r = app.clone();
    let outbound_r = outbound_tx.clone();
    let hot_sem_r = hot_sem.clone();
    let normal_sem_r = normal_sem.clone();
    let in_flight_r = in_flight.clone();
    let in_flight_empty_r = in_flight_empty.clone();
    let shutdown_r = shutdown_token.clone();
    let panic_tracker_r = panic_tracker.clone();
    let shutdown_rpc_started_r = shutdown_rpc_started.clone();

    let mut read_handle = tokio::spawn(async move {
        let _read_guard = SdkReadGuard {
            host_proxy: host_proxy_r,
            pending: pending_r.clone(),
        };
        let mut stdin = reader;
        loop {
            let body = match read_frame(&mut stdin).await {
                Ok(b) => b,
                Err(ProtocolError::TransportClosed) => {
                    tracing::debug!("stdin EOF，读任务退出");
                    break;
                }
                Err(e) => {
                    tracing::error!("读取帧失败，读任务退出: {}", e);
                    break;
                }
            };

            let msg: Message = match serde_json::from_slice(&body) {
                Ok(m) => m,
                Err(e) => {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!("解析宿主消息失败 ({} bytes): {}", body.len(), e);
                    }
                    continue;
                }
            };
            match msg {
                Message::Response(resp) => {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            "收到宿主响应 ({} bytes): {:?}",
                            body.len(),
                            summarize_message(&Message::Response(resp.clone()))
                        );
                    }
                    let pending_tx = match &resp.id {
                        RequestId::Number(id) => pending_r.remove(id).map(|(_, tx)| tx),
                        RequestId::String(_) => None,
                    };
                    if let Some(tx) = pending_tx {
                        let result = if let Some(err) = resp.error {
                            Err(err)
                        } else {
                            Ok(resp.result)
                        };
                        let _ = tx.send(result);
                    } else {
                        tracing::warn!("收到未知的响应 id={}，可能已超时或被取消", resp.id);
                    }
                }
                Message::Notification(notif) => {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            "收到宿主通知 ({} bytes): method={} params={}",
                            body.len(),
                            notif.method,
                            summarize_raw(notif.params.as_deref())
                        );
                    }
                    if notif.method == cancel_methods::CANCEL_REQUEST {
                        match parse_raw::<CancelRequestParams>(notif.params.as_deref()) {
                            Ok(cancel) => {
                                if let Some((_, abort_handle)) = in_flight_r.remove(&cancel.id) {
                                    tracing::debug!(
                                        "收到 $/cancelRequest，中止在途请求 id={}",
                                        cancel.id
                                    );
                                    abort_handle.abort();
                                    if in_flight_r.is_empty() {
                                        in_flight_empty_r.notify_waiters();
                                    }
                                } else {
                                    tracing::trace!(
                                        "收到 $/cancelRequest(id={})，请求已不在途",
                                        cancel.id
                                    );
                                }
                            }
                            Err(e) => {
                                tracing::warn!("解析 $/cancelRequest 参数失败: {}", e);
                            }
                        }
                    } else {
                        let handled = if let Some(ref proxy) = host_proxy_evt {
                            SCOPED_HOST_PROXY.sync_scope(Arc::clone(proxy), || {
                                events::dispatch(&notif.method, notif.params.as_deref())
                            })
                        } else {
                            events::dispatch(&notif.method, notif.params.as_deref())
                        };
                        if !handled {
                            tracing::trace!("忽略未知通知: {}", notif.method);
                        }
                    }
                }
                Message::Request(req) => {
                    let permit = if req.method == plugin_methods::SHUTDOWN {
                        // plugin/shutdown 豁免常规池信号量（受单飞 AtomicBool 守卫），
                        // 确保即便 16 个常规请求全部挂起，关停清理钩子仍能立即执行且不会并发重入。
                        if shutdown_rpc_started_r.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            let outbound_dup = outbound_r.clone();
                            let dup_id = req.id;
                            tokio::spawn(async move {
                                send_response(&outbound_dup, Response::ok(dup_id, None)).await;
                            });
                            continue;
                        }
                        None
                    } else {
                        let (sem, pool_name) = if is_hot_path_method(&req.method) {
                            (&hot_sem_r, "hot-path")
                        } else {
                            (&normal_sem_r, "normal")
                        };
                        match sem.clone().try_acquire_owned() {
                            Ok(p) => Some(p),
                            Err(_) => {
                                // 给同一批 fill_buf 中刚 spawn 的短请求一次调度机会再重试，绝不长时间阻塞 read_task
                                tokio::task::yield_now().await;
                                match sem.clone().try_acquire_owned() {
                                    Ok(p) => Some(p),
                                    Err(_) => {
                                        tracing::warn!(
                                            "插件 {} 并发信号量已满（{}），拒绝请求 method={} id={}",
                                            pool_name,
                                            max_concurrency,
                                            req.method,
                                            req.id
                                        );
                                        send_error_nonblocking(
                                            &outbound_r,
                                            req.id,
                                            JsonRpcError::new(
                                                codes::INTERNAL_ERROR,
                                                format!(
                                                    "plugin busy: {pool_name} concurrency limit reached"
                                                ),
                                            ),
                                        );
                                        continue;
                                    }
                                }
                            }
                        }
                    };

                    let (gate_tx, gate_rx) = oneshot::channel::<()>();
                    let req_id_task = req.id.clone();
                    let req_id_map = req.id.clone();
                    let in_flight_task = in_flight_r.clone();
                    let in_flight_empty_task = in_flight_empty_r.clone();
                    let app_task = app_r.clone();
                    let outbound_task = outbound_r.clone();
                    let shutdown_task = shutdown_r.clone();
                    let panic_tracker_task = panic_tracker_r.clone();

                    let join_handle = tokio::spawn(async move {
                        let _permit = permit;
                        // 等待 read_task 完成 in_flight 插入，消除极快任务提前 remove 的竞态
                        let _ = gate_rx.await;
                        let _cleanup = InFlightCleanup {
                            in_flight: in_flight_task,
                            in_flight_empty: in_flight_empty_task,
                            id: req_id_task,
                        };

                        if shutdown_task.is_cancelled() {
                            return;
                        }

                        if tracing::enabled!(tracing::Level::DEBUG) {
                            tracing::debug!(
                                "dispatch 收到请求: method={} id={} params={}",
                                req.method,
                                req.id,
                                summarize_raw(req.params.as_deref())
                            );
                        }

                        let id_for_resp = req.id.clone();
                        let method_for_log = req.method.clone();
                        let fut = AssertUnwindSafe(dispatch(
                            &app_task,
                            &req.method,
                            req.params.as_deref(),
                        ))
                        .catch_unwind();

                        let outcome = tokio::select! {
                            biased;
                            _ = shutdown_task.cancelled() => {
                                tracing::debug!(
                                    "请求因运行时关闭被取消: method={} id={}",
                                    method_for_log,
                                    id_for_resp
                                );
                                return;
                            }
                            res = fut => res,
                        };

                        match outcome {
                            Ok(Ok(value)) => {
                                send_response(&outbound_task, Response::ok(id_for_resp, value))
                                    .await;
                            }
                            Ok(Err(err)) => {
                                send_response(&outbound_task, Response::err(id_for_resp, err))
                                    .await;
                            }
                            Err(panic_payload) => {
                                let msg = panic_message(&*panic_payload);
                                tracing::error!(
                                    "插件请求处理 panic: method={} id={} error={}",
                                    method_for_log,
                                    id_for_resp,
                                    msg
                                );
                                let err = JsonRpcError::new(
                                    codes::INTERNAL_ERROR,
                                    format!("plugin handler panicked: {msg}"),
                                );
                                send_response(&outbound_task, Response::err(id_for_resp, err))
                                    .await;
                                panic_tracker_task.record_panic();
                            }
                        }
                    });
                    in_flight_r.insert(req_id_map, join_handle.abort_handle());
                    let _ = gate_tx.send(());
                }
            }
        }
    });

    // 等待读任务退出（EOF / 帧错误）或 5s 内 3 次 panic 触发受控退出
    let exit_reason = tokio::select! {
        _ = &mut read_handle => {
            // SdkReadGuard 已标记 closed 并失败全部 pending_r；给刚被唤醒的在途任务短暂收尾窗口
            if !in_flight.is_empty() {
                let _ = tokio::time::timeout(
                    EOF_IN_FLIGHT_GRACE,
                    wait_for_in_flight_empty(&in_flight, &in_flight_empty),
                )
                .await;
            }
            shutdown_token.cancel();
            for entry in in_flight.iter() {
                entry.value().abort();
            }
            RuntimeExitReason::Eof
        }
        _ = panic_tracker.exit_token.cancelled() => {
            read_handle.abort();
            let _ = (&mut read_handle).await;
            fail_all_pending(&host_proxy, &pending);
            shutdown_token.cancel();
            for entry in in_flight.iter() {
                entry.value().abort();
            }
            RuntimeExitReason::PanicThresholdExceeded
        }
    };

    write_shutdown.cancel();
    if tokio::time::timeout(WRITE_DRAIN_TIMEOUT, &mut write_handle)
        .await
        .is_err()
    {
        write_handle.abort();
    }
    if let Some(handle) = log_handle {
        handle.abort();
    }
    exit_reason
}

/// 读取单条 LSP 风格 Content-Length 帧消息（复用协议层 `FrameHeaderParser` 有界状态机）。
/// 返回原始 JSON 字节，或在 EOF / 帧头非法 / 超限 / I/O 失败时返回结构化 `ProtocolError`。
async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, ProtocolError> {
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

/// 将返回值直接序列化为原始 JSON（跳过 `serde_json::Value` DOM），失败映射为结构化 `INTERNAL_ERROR`。
fn to_raw_result(
    val: &(impl serde::Serialize + ?Sized),
) -> Result<Option<Box<RawValue>>, JsonRpcError> {
    to_raw(val).map(Some).map_err(|e| {
        JsonRpcError::new(
            codes::INTERNAL_ERROR,
            format!("serialize response failed: {e}"),
        )
    })
}

/// 构造无显式 `PluginContext` 载荷请求使用的追踪上下文（附带方法名与已知插件 id）。
fn synthetic_trace_ctx(app: &PluginApp, method: &str) -> PluginContext {
    let mut ctx = PluginContext::new(method);
    if let Some(plugin_id) = crate::current_plugin_id()
        .or_else(|| app.plugin.as_ref().map(|p| p.component_id().to_string()))
    {
        ctx.with_plugin_id(plugin_id);
    }
    ctx
}

fn require_plugin(app: &PluginApp) -> Result<&dyn Plugin, JsonRpcError> {
    app.plugin.as_deref().ok_or_else(|| {
        JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            "plugin has no main Plugin component",
        )
    })
}

async fn dispatch(
    app: &PluginApp,
    method: &str,
    params: Option<&RawValue>,
) -> Result<Option<Box<RawValue>>, JsonRpcError> {
    if let Some(ref proxy) = app.host_proxy {
        SCOPED_HOST_PROXY
            .scope(Arc::clone(proxy), dispatch_traced(app, method, params))
            .await
    } else {
        dispatch_traced(app, method, params).await
    }
}

async fn dispatch_traced(
    app: &PluginApp,
    method: &str,
    params: Option<&RawValue>,
) -> Result<Option<Box<RawValue>>, JsonRpcError> {
    match method {
        plugin_methods::QUERY => {
            let p: QueryParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            trace::instrument(&p.ctx, async {
                let plugin = require_plugin(app)?;
                let response = plugin
                    .query(&p.ctx, &p.query)
                    .await
                    .map_err(|e| JsonRpcError::new(codes::PLUGIN_ERROR, e.to_string()))?;
                to_raw_result(&response)
            })
            .await
        }
        // 第一候选项精判与动态预览（插件级语义）：粗筛命中后按需调用插件精判。
        plugin_methods::MATCH_CANDIDATE => {
            let p: MatchCandidateParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            trace::instrument(&p.ctx, async {
                let plugin = require_plugin(app)?;
                let outcome = plugin.match_candidate(&p.ctx, &p.request).await;
                to_raw_result(&outcome)
            })
            .await
        }
        plugin_methods::EXECUTE_ACTION => {
            let p: ExecuteActionParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            trace::instrument(&p.ctx, async {
                let plugin = require_plugin(app)?;
                plugin
                    .execute_action(&p.ctx, &p.action_id, p.payload)
                    .await
                    .map_err(|e| JsonRpcError::new(codes::PLUGIN_ERROR, e.to_string()))?;
                Ok(None)
            })
            .await
        }
        // 插件初始化钩子：宿主在注册完成后调用（内置插件在启动期统一 init）。
        // 远端进程无宿主 PluginHandle（跨进程不可序列化），以 None 传入，
        // 平台能力经 host() 的 host/* RPC 访问——与内置插件语义对等。
        plugin_methods::INIT => {
            let p: InitParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            trace::instrument(&p.ctx, async {
                let plugin = require_plugin(app)?;
                plugin
                    .init(&p.ctx, None)
                    .await
                    .map_err(|e| JsonRpcError::new(codes::PLUGIN_ERROR, e.to_string()))?;
                Ok(None)
            })
            .await
        }
        _ => {
            let ctx = synthetic_trace_ctx(app, method);
            trace::instrument(&ctx, dispatch_other(app, method, params)).await
        }
    }
}

async fn dispatch_other(
    app: &PluginApp,
    method: &str,
    params: Option<&RawValue>,
) -> Result<Option<Box<RawValue>>, JsonRpcError> {
    match method {
        // 初始化请求：记录插件 id 并返回协议版本信息。
        plugin_methods::INITIALIZE => {
            let p: InitializeParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            // 记录插件 id：t_key() 据此自动补 `plugin.<id>.` 前缀
            crate::set_plugin_id(&p.plugin_id);
            let result = InitializeResult {
                protocol_version: PROTOCOL_VERSION.to_string(),
            };
            to_raw_result(&result)
        }
        // 返回这个插件实现的全部已注册组件（可选 Plugin + DataSource / ActionExecutor 等）
        plugin_methods::GET_COMPONENTS => {
            let mut components = Vec::new();
            if let Some(plugin) = &app.plugin {
                components.push(ComponentDescriptor {
                    component_id: plugin.component_id().to_string(),
                    component_name: plugin.component_name().to_string(),
                    component_description: plugin.component_description().to_string(),
                    component_type: plugin.component_type(),
                    kind: ComponentKind::Plugin,
                    priority: plugin.priority(),
                });
            }
            for ds in &app.data_sources {
                components.push(ComponentDescriptor {
                    component_id: ds.component_id().to_string(),
                    component_name: ds.component_name().to_string(),
                    component_description: ds.component_description().to_string(),
                    component_type: ds.component_type(),
                    kind: ComponentKind::DataSource,
                    priority: ds.priority(),
                });
            }
            for ex in &app.executors {
                components.push(ComponentDescriptor {
                    component_id: ex.component_id().to_string(),
                    component_name: ex.component_name().to_string(),
                    component_description: ex.component_description().to_string(),
                    component_type: ex.component_type(),
                    kind: ComponentKind::ActionExecutor {
                        target_types: ex.supported_target_types(),
                    },
                    priority: ex.priority(),
                });
            }
            for engine in &app.search_engines {
                components.push(ComponentDescriptor {
                    component_id: engine.component_id().to_string(),
                    component_name: engine.component_name().to_string(),
                    component_description: engine.component_description().to_string(),
                    component_type: engine.component_type(),
                    kind: ComponentKind::SearchEngine,
                    priority: engine.priority(),
                });
            }
            for booster in &app.score_boosters {
                components.push(ComponentDescriptor {
                    component_id: booster.component_id().to_string(),
                    component_name: booster.component_name().to_string(),
                    component_description: booster.component_description().to_string(),
                    component_type: booster.component_type(),
                    kind: ComponentKind::ScoreBooster,
                    priority: booster.priority(),
                });
            }
            for optimizer in &app.keyword_optimizers {
                components.push(ComponentDescriptor {
                    component_id: optimizer.component_id().to_string(),
                    component_name: optimizer.component_name().to_string(),
                    component_description: optimizer.component_description().to_string(),
                    component_type: optimizer.component_type(),
                    kind: ComponentKind::KeywordOptimizer,
                    priority: optimizer.priority(),
                });
            }
            for injector in &app.keyword_injectors {
                components.push(ComponentDescriptor {
                    component_id: injector.component_id().to_string(),
                    component_name: injector.component_name().to_string(),
                    component_description: injector.component_description().to_string(),
                    component_type: injector.component_type(),
                    kind: ComponentKind::KeywordInjector,
                    priority: injector.priority(),
                });
            }
            to_raw_result(&components)
        }
        // 返回指定组件的注册配置项
        plugin_methods::GET_SETTINGS_SCHEMA => {
            let p: GetSettingsSchemaParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            to_raw_result(&conf.setting_schema())
        }
        // 返回指定组件当前的配置值
        plugin_methods::GET_SETTINGS => {
            let p: GetSettingsParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            to_raw_result(&conf.get_settings())
        }
        // 返回指定组件的默认启用状态
        plugin_methods::GET_DEFAULT_ENABLED => {
            let p: GetDefaultEnabledParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            to_raw_result(&conf.default_enabled())
        }
        // 宿主下发新的配置值，指定组件据此更新自身行为
        plugin_methods::APPLY_SETTINGS => {
            let p: ApplySettingsParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            conf.apply_settings(p.settings)
                .await
                .map_err(|e| JsonRpcError::new(codes::PLUGIN_ERROR, e.to_string()))?;
            Ok(None)
        }
        // 验证一组配置值是否合法（不会实际应用），返回验证结果或错误信息
        plugin_methods::VALIDATE_SETTINGS => {
            let p: ValidateSettingsParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            let result = match conf.validate_settings(&p.settings).await {
                Ok(()) => ValidateSettingsResult { error: None },
                Err(e) => ValidateSettingsResult {
                    error: Some(e.to_string()),
                },
            };
            to_raw_result(&result)
        }
        // 返回裸数组：宿主 discover 流程以 `Vec<ConfigActionDef>` 反序列化
        // （与 get_settings_schema 的裸数组约定一致），包装结构会解析失败。
        plugin_methods::CONFIG_ACTIONS => {
            let p: ConfigActionsParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            to_raw_result(&conf.config_actions())
        }
        plugin_methods::EXECUTE_CONFIG_ACTION => {
            let p: ExecuteConfigActionParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            let val = conf
                .execute_config_action(&p.action, &p.params)
                .await
                .map_err(|e| JsonRpcError::new(codes::PLUGIN_ERROR, e.to_string()))?;
            to_raw_result(&val)
        }
        // 查询匹配裁决（插件级语义）：宿主在路由阶段询问本插件是否接管当前输入。
        // 请求携带该插件声明的触发词：默认实现据此做框架关键词判定（覆盖者可忽略）。
        plugin_methods::MATCH_QUERY => {
            let p: MatchQueryParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let plugin = require_plugin(app)?;
            to_raw_result(&plugin.match_query(&p.raw_query, &p.trigger_keywords).await)
        }
        // 插件交互策略（查询触发方式/防抖/按键绑定）：宿主在会话推送时读取。
        plugin_methods::INTERACTION_POLICY => {
            let _p: InteractionPolicyParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let plugin = require_plugin(app)?;
            to_raw_result(&plugin.interaction_policy())
        }
        // DataSource 组件：采集候选项（与内置数据源对等）
        plugin_methods::FETCH_CANDIDATES => {
            let p: FetchCandidatesParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let ds = find_data_source(app, &p.component_id)?;
            let cache = ds.fetch_candidates().await;
            to_raw_result(&FetchCandidatesResult {
                candidates: cache.get_candidates().clone(),
            })
        }
        // ActionExecutor 组件：支持的目标类型列表
        plugin_methods::SUPPORTED_TARGET_TYPES => {
            let p: SupportedTargetTypesParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let ex = find_executor(app, &p.component_id)?;
            to_raw_result(&ex.supported_target_types())
        }
        // ActionExecutor 组件：支持的动作列表（与内置 supported_actions() 语义一致，
        // 不区分 target_type——宿主按 (id, label) 去重合并）
        plugin_methods::SUPPORTED_ACTIONS => {
            let p: SupportedActionsParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let ex = find_executor(app, &p.component_id)?;
            to_raw_result(&ex.supported_actions())
        }
        // ActionExecutor 组件：执行动作（完整 ExecutionContext 原样下发）
        plugin_methods::EXECUTOR_EXECUTE => {
            let p: ExecutorExecuteParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let ex = find_executor(app, &p.component_id)?;
            let result = match ex.execute(&p.execution_ctx, &p.action_id).await {
                Ok(()) => ExecutorExecuteResult { error: None },
                Err(e) => ExecutorExecuteResult {
                    error: Some(e.to_string()),
                },
            };
            to_raw_result(&result)
        }
        // 候选索引分片同步：宿主推送轻量化 `CandidateIndexEntry` 分片，收齐后原子切换可用版本
        plugin_methods::SYNC_CANDIDATES => {
            let p: SyncCandidatesParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            app.store_candidate_index_chunk(p)?;
            Ok(None)
        }
        // SearchEngine 组件：基于本地已同步的 `CandidateIndex` 计算分数（版本失配回 `-32007`）
        plugin_methods::CALCULATE_SCORES => {
            let p: CalculateScoresParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let engine = find_search_engine(app, &p.component_id)?;
            let index = app.get_candidate_index(p.cache_version)?;
            let scored = engine.calculate_scores(&index, &p.query).await;
            to_raw_result(&scored)
        }
        // ScoreBooster 组件：基于本地已同步的 `CandidateIndex` 增强分数
        plugin_methods::BOOSTER_BOOST => {
            let p: BoosterBoostParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let booster = find_score_booster(app, &p.component_id)?;
            let index = app.get_candidate_index(p.cache_version)?;
            let mut scored = p.scored;
            booster.boost(&mut scored, &index, &p.query).await;
            to_raw_result(&scored)
        }
        // ScoreBooster 组件：记录用户确认（选中候选 → 学习用户习惯）
        plugin_methods::BOOSTER_RECORD => {
            let p: BoosterRecordParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let booster = find_score_booster(app, &p.component_id)?;
            let index = app.get_candidate_index(p.cache_version)?;
            booster.record(p.candidate_id, &index, &p.query).await;
            Ok(None)
        }
        // KeywordOptimizer 组件：声明属性（input_source / priority 经 info RPC 上报）
        plugin_methods::KEYWORD_OPTIMIZER_INFO => {
            let p: KeywordOptimizerInfoParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let optimizer = find_keyword_optimizer(app, &p.component_id)?;
            to_raw_result(&KeywordOptimizerInfo {
                input_source: optimizer.input_source(),
                priority: optimizer.get_priority(),
            })
        }
        // KeywordOptimizer 组件：优化单个关键词
        plugin_methods::KEYWORD_OPTIMIZE => {
            let p: KeywordOptimizeParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let optimizer = find_keyword_optimizer(app, &p.component_id)?;
            to_raw_result(&optimizer.optimize(&p.keyword).await)
        }
        // KeywordOptimizer 组件：批量优化一组关键词
        plugin_methods::KEYWORD_OPTIMIZE_BATCH => {
            let p: KeywordOptimizeBatchParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let optimizer = find_keyword_optimizer(app, &p.component_id)?;
            to_raw_result(&optimizer.optimize_batch(&p.keywords).await)
        }
        // KeywordInjector 组件：对单个候选注入关键词
        plugin_methods::KEYWORD_INJECT => {
            let p: KeywordInjectParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let injector = find_keyword_injector(app, &p.component_id)?;
            to_raw_result(&injector.inject_keywords(&p.candidate).await)
        }
        // KeywordInjector 组件：批量对一组候选注入关键词
        plugin_methods::KEYWORD_INJECT_BATCH => {
            let p: KeywordInjectBatchParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let injector = find_keyword_injector(app, &p.component_id)?;
            to_raw_result(&injector.inject_keywords_batch(&p.candidates).await)
        }
        // 宿主通知指定组件启用状态变更
        plugin_methods::ON_ENABLED_CHANGED => {
            let p: OnEnabledChangedParams = parse_raw(params)
                .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
            let conf = find_configurable(app, &p.component_id)?;
            conf.on_enabled_changed(p.enabled).await;
            Ok(None)
        }
        // 宿主通知插件进程停机：依次执行全部已注册组件的 `Configurable::shutdown()` 及 `on_shutdown` 回调
        plugin_methods::SHUTDOWN => {
            if let Some(plugin) = &app.plugin {
                plugin.shutdown().await;
            }
            for ds in &app.data_sources {
                ds.shutdown().await;
            }
            for ex in &app.executors {
                ex.shutdown().await;
            }
            for engine in &app.search_engines {
                engine.shutdown().await;
            }
            for booster in &app.score_boosters {
                booster.shutdown().await;
            }
            for optimizer in &app.keyword_optimizers {
                optimizer.shutdown().await;
            }
            for injector in &app.keyword_injectors {
                injector.shutdown().await;
            }
            let hooks = {
                let mut guard = app.on_shutdown.lock().expect("on_shutdown mutex poisoned");
                std::mem::take(&mut *guard)
            };
            for hook in hooks {
                hook().await;
            }
            Ok(None)
        }
        _ => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("method not found: {}", method),
        )),
    }
}

/// 将 `ComponentEntry` 统一转为 `&dyn Configurable`，供查找与批量停机复用。
fn as_configurable(entry: &ComponentEntry) -> &dyn Configurable {
    match entry {
        ComponentEntry::Plugin(p) => p.as_ref(),
        ComponentEntry::DataSource(ds) => ds.as_ref(),
        ComponentEntry::Executor(ex) => ex.as_ref(),
        ComponentEntry::SearchEngine(engine) => engine.as_ref(),
        ComponentEntry::ScoreBooster(booster) => booster.as_ref(),
        ComponentEntry::KeywordOptimizer(optimizer) => optimizer.as_ref(),
        ComponentEntry::KeywordInjector(injector) => injector.as_ref(),
    }
}

/// 按 component_id 查找 Configurable 组件（Plugin / DataSource / ActionExecutor 等皆可）。
/// 组件未注册时返回 METHOD_NOT_FOUND。
fn find_configurable<'a>(
    app: &'a PluginApp,
    component_id: &str,
) -> Result<&'a dyn Configurable, JsonRpcError> {
    let entry = app.by_id.get(component_id).ok_or_else(|| {
        JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("component not found: {component_id}"),
        )
    })?;
    Ok(as_configurable(entry))
}

/// 按 component_id 查找 DataSource 组件。
fn find_data_source<'a>(
    app: &'a PluginApp,
    component_id: &str,
) -> Result<&'a dyn DataSource, JsonRpcError> {
    match app.by_id.get(component_id) {
        Some(ComponentEntry::DataSource(ds)) => Ok(ds.as_ref()),
        Some(_) => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("component is not a data source: {component_id}"),
        )),
        None => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("data source not found: {component_id}"),
        )),
    }
}

/// 按 component_id 查找 ActionExecutor 组件。
fn find_executor<'a>(
    app: &'a PluginApp,
    component_id: &str,
) -> Result<&'a dyn ActionExecutor, JsonRpcError> {
    match app.by_id.get(component_id) {
        Some(ComponentEntry::Executor(ex)) => Ok(ex.as_ref()),
        Some(_) => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("component is not an executor: {component_id}"),
        )),
        None => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("executor not found: {component_id}"),
        )),
    }
}
/// 按 component_id 查找 SearchEngine 组件。
fn find_search_engine<'a>(
    app: &'a PluginApp,
    component_id: &str,
) -> Result<&'a dyn SearchEngine, JsonRpcError> {
    match app.by_id.get(component_id) {
        Some(ComponentEntry::SearchEngine(engine)) => Ok(engine.as_ref()),
        Some(_) => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("component is not a search engine: {component_id}"),
        )),
        None => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("search engine not found: {component_id}"),
        )),
    }
}

/// 按 component_id 查找 ScoreBooster 组件。
fn find_score_booster<'a>(
    app: &'a PluginApp,
    component_id: &str,
) -> Result<&'a dyn ScoreBooster, JsonRpcError> {
    match app.by_id.get(component_id) {
        Some(ComponentEntry::ScoreBooster(booster)) => Ok(booster.as_ref()),
        Some(_) => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("component is not a score booster: {component_id}"),
        )),
        None => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("score booster not found: {component_id}"),
        )),
    }
}

/// 按 component_id 查找 KeywordOptimizer 组件。
fn find_keyword_optimizer<'a>(
    app: &'a PluginApp,
    component_id: &str,
) -> Result<&'a dyn KeywordOptimizer, JsonRpcError> {
    match app.by_id.get(component_id) {
        Some(ComponentEntry::KeywordOptimizer(optimizer)) => Ok(optimizer.as_ref()),
        Some(_) => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("component is not a keyword optimizer: {component_id}"),
        )),
        None => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("keyword optimizer not found: {component_id}"),
        )),
    }
}

/// 按 component_id 查找 KeywordInjector 组件。
fn find_keyword_injector<'a>(
    app: &'a PluginApp,
    component_id: &str,
) -> Result<&'a dyn KeywordInjector, JsonRpcError> {
    match app.by_id.get(component_id) {
        Some(ComponentEntry::KeywordInjector(injector)) => Ok(injector.as_ref()),
        Some(_) => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("component is not a keyword injector: {component_id}"),
        )),
        None => Err(JsonRpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("keyword injector not found: {component_id}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hare_plugin_api::config::{ComponentCore, ComponentType, SettingDefinition};
    use hare_plugin_api::{
        CandidateId, CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest,
        ExecutionTarget, PluginContext, PluginError, PluginHandle, Query, QueryResponse,
        ScoredCandidate,
    };
    use hare_plugin_protocol::jsonrpc::Request;

    struct StubMatchPlugin {
        core: ComponentCore,
    }

    #[async_trait]
    impl Configurable for StubMatchPlugin {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for StubMatchPlugin {
        async fn init(
            &self,
            _ctx: &PluginContext,
            _handle: Option<Arc<PluginHandle>>,
        ) -> Result<(), PluginError> {
            Ok(())
        }

        async fn query(
            &self,
            _ctx: &PluginContext,
            _query: &Query,
        ) -> Result<QueryResponse, PluginError> {
            Ok(QueryResponse::Empty)
        }

        async fn execute_action(
            &self,
            _ctx: &PluginContext,
            _action_id: &str,
            _payload: serde_json::Value,
        ) -> Result<(), PluginError> {
            Ok(())
        }

        async fn match_candidate(
            &self,
            ctx: &PluginContext,
            req: &CandidateMatchRequest,
        ) -> CandidateMatchOutcome {
            match req.rule_id.as_str() {
                "hit" => CandidateMatchOutcome::Matched(CandidateMatchPreview {
                    title: format!("{} -> {}", ctx.trace_id, req.raw_query),
                    subtitle: "preview".into(),
                    icon: None,
                    tier_override: None,
                    actions: Vec::new(),
                }),
                "reject" => CandidateMatchOutcome::Rejected,
                _ => CandidateMatchOutcome::Unavailable,
            }
        }
    }

    /// 验证 `dispatch` 将 `plugin/match_candidate` 路由到 `Plugin::match_candidate` 并序列化三态返回值。
    #[tokio::test]
    async fn dispatch_routes_match_candidate_to_plugin() {
        let app = PluginApp::new(StubMatchPlugin {
            core: ComponentCore::new(
                "com.example.sdk".into(),
                "SDK Test".into(),
                String::new(),
                ComponentType::Plugin,
                100,
            ),
        });

        for (rule_id, expected) in [
            (
                "hit",
                CandidateMatchOutcome::Matched(CandidateMatchPreview {
                    title: "trace-sdk -> hello".into(),
                    subtitle: "preview".into(),
                    icon: None,
                    tier_override: None,
                    actions: Vec::new(),
                }),
            ),
            ("reject", CandidateMatchOutcome::Rejected),
            ("other", CandidateMatchOutcome::Unavailable),
        ] {
            let params = to_raw(&MatchCandidateParams {
                plugin_id: "com.example.sdk".into(),
                ctx: PluginContext::new("trace-sdk"),
                request: CandidateMatchRequest {
                    rule_id: rule_id.into(),
                    raw_query: "hello".into(),
                    is_paste: false,
                },
            })
            .unwrap();
            let raw = dispatch(&app, plugin_methods::MATCH_CANDIDATE, Some(params.as_ref()))
                .await
                .expect("dispatch should succeed");
            let parsed: CandidateMatchOutcome = parse_raw(raw.as_deref()).unwrap();
            assert_eq!(parsed, expected);
        }
    }

    struct ConcurrentTestSignals {
        entered_rx: oneshot::Receiver<()>,
        dropped_rx: oneshot::Receiver<()>,
        locale_rx: oneshot::Receiver<Result<String, crate::host_proxy::HostError>>,
    }

    struct ConcurrentTestPlugin {
        core: ComponentCore,
        query_entered_tx: std::sync::Mutex<Option<oneshot::Sender<()>>>,
        query_dropped_tx: std::sync::Mutex<Option<oneshot::Sender<()>>>,
        locale_result_tx:
            std::sync::Mutex<Option<oneshot::Sender<Result<String, crate::host_proxy::HostError>>>>,
    }

    impl ConcurrentTestPlugin {
        fn new() -> (Self, ConcurrentTestSignals) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (dropped_tx, dropped_rx) = oneshot::channel();
            let (locale_tx, locale_rx) = oneshot::channel();
            let plugin = Self {
                core: ComponentCore::new(
                    "com.example.concurrent".into(),
                    "Concurrent Test".into(),
                    String::new(),
                    ComponentType::Plugin,
                    100,
                ),
                query_entered_tx: std::sync::Mutex::new(Some(entered_tx)),
                query_dropped_tx: std::sync::Mutex::new(Some(dropped_tx)),
                locale_result_tx: std::sync::Mutex::new(Some(locale_tx)),
            };
            (
                plugin,
                ConcurrentTestSignals {
                    entered_rx,
                    dropped_rx,
                    locale_rx,
                },
            )
        }
    }

    #[async_trait]
    impl Configurable for ConcurrentTestPlugin {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    #[async_trait]
    impl Plugin for ConcurrentTestPlugin {
        async fn init(
            &self,
            _ctx: &PluginContext,
            _handle: Option<Arc<PluginHandle>>,
        ) -> Result<(), PluginError> {
            Ok(())
        }

        async fn query(
            &self,
            _ctx: &PluginContext,
            query: &Query,
        ) -> Result<QueryResponse, PluginError> {
            match query.raw_query.as_str() {
                "slow" => {
                    struct DropNotify(Option<oneshot::Sender<()>>);
                    impl Drop for DropNotify {
                        fn drop(&mut self) {
                            if let Some(tx) = self.0.take() {
                                let _ = tx.send(());
                            }
                        }
                    }
                    if let Some(tx) = self.query_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _guard = DropNotify(self.query_dropped_tx.lock().unwrap().take());
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    Ok(QueryResponse::Empty)
                }
                "panic" => panic!("boom"),
                "host_locale" => {
                    if let Some(tx) = self.query_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let res = host().get_locale().await;
                    if let Some(tx) = self.locale_result_tx.lock().unwrap().take() {
                        let _ = tx.send(res);
                    }
                    Ok(QueryResponse::Empty)
                }
                _ => Ok(QueryResponse::Empty),
            }
        }

        async fn execute_action(
            &self,
            _ctx: &PluginContext,
            _action_id: &str,
            _payload: serde_json::Value,
        ) -> Result<(), PluginError> {
            Ok(())
        }

        async fn match_candidate(
            &self,
            _ctx: &PluginContext,
            req: &CandidateMatchRequest,
        ) -> CandidateMatchOutcome {
            CandidateMatchOutcome::Matched(CandidateMatchPreview {
                title: req.raw_query.clone(),
                subtitle: "fast".into(),
                icon: None,
                tier_override: None,
                actions: Vec::new(),
            })
        }
    }

    async fn write_sdk_frame(writer: &mut tokio::io::DuplexStream, msg: &Message) {
        let payload = serde_json::to_vec(msg).unwrap();
        let frame = hare_plugin_protocol::codec::encode_frame(&payload);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            writer.write_all(&frame).await.unwrap();
            writer.flush().await.unwrap();
        })
        .await
        .expect("write_sdk_frame must finish within 2s");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_query_does_not_block_concurrent_match_candidate_or_cancel() {
        let (plugin, signals) = ConcurrentTestPlugin::new();
        let entered_rx = signals.entered_rx;
        let dropped_rx = signals.dropped_rx;
        let app = Arc::new(PluginApp::new(plugin));
        let (mut host_to_sdk_w, host_to_sdk_r) = tokio::io::duplex(64 * 1024);
        let (sdk_to_host_w, sdk_to_host_r) = tokio::io::duplex(64 * 1024);

        let runtime_task = tokio::spawn(run_with_io(
            app,
            BufReader::new(host_to_sdk_r),
            sdk_to_host_w,
        ));

        let query_params = to_raw(&QueryParams {
            plugin_id: "com.example.concurrent".into(),
            ctx: PluginContext::new("trace-slow"),
            query: Query {
                id: "q1".into(),
                raw_query: "slow".into(),
                search_term: "slow".into(),
                confirm: false,
                is_paste: false,
            },
        })
        .unwrap();
        write_sdk_frame(
            &mut host_to_sdk_w,
            &Message::Request(Request::new(
                1u64,
                plugin_methods::QUERY,
                Some(query_params),
            )),
        )
        .await;

        tokio::time::timeout(std::time::Duration::from_millis(500), entered_rx)
            .await
            .expect("slow query should enter handler")
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let start = std::time::Instant::now();
        for i in 0..20u64 {
            let params = to_raw(&MatchCandidateParams {
                plugin_id: "com.example.concurrent".into(),
                ctx: PluginContext::new("trace-fast"),
                request: CandidateMatchRequest {
                    rule_id: "r1".into(),
                    raw_query: format!("item-{i}"),
                    is_paste: false,
                },
            })
            .unwrap();
            write_sdk_frame(
                &mut host_to_sdk_w,
                &Message::Request(Request::new(
                    100 + i,
                    plugin_methods::MATCH_CANDIDATE,
                    Some(params),
                )),
            )
            .await;
        }

        let mut sdk_reader = BufReader::new(sdk_to_host_r);
        for _ in 0..20 {
            let body = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                read_frame(&mut sdk_reader),
            )
            .await
            .expect("20 concurrent match_candidate must finish in < 100ms without being blocked by slow query")
            .expect("frame read ok");
            let msg: Message = serde_json::from_slice(&body).unwrap();
            match msg {
                Message::Response(resp) => {
                    assert!(resp.error.is_none(), "unexpected error: {:?}", resp.error);
                    let outcome: CandidateMatchOutcome = parse_raw(resp.result.as_deref()).unwrap();
                    assert!(matches!(outcome, CandidateMatchOutcome::Matched(_)));
                }
                other => panic!("expected Response, got {other:?}"),
            }
        }
        assert!(start.elapsed() < std::time::Duration::from_millis(100));

        // 发送 $/cancelRequest(id=1)，验证慢 query 被及时中止
        write_sdk_frame(
            &mut host_to_sdk_w,
            &Message::Notification(
                hare_plugin_protocol::jsonrpc::Notification::with_params(
                    hare_plugin_protocol::methods::cancel::CANCEL_REQUEST,
                    &CancelRequestParams {
                        id: RequestId::Number(1),
                    },
                )
                .unwrap(),
            ),
        )
        .await;

        tokio::time::timeout(std::time::Duration::from_millis(300), dropped_rx)
            .await
            .expect("slow query must be aborted promptly on $/cancelRequest")
            .unwrap();

        drop(host_to_sdk_w);
        let reason = tokio::time::timeout(std::time::Duration::from_millis(500), runtime_task)
            .await
            .expect("runtime exits on EOF")
            .unwrap();
        assert_eq!(reason, RuntimeExitReason::Eof);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_panic_returns_internal_error_without_hanging_process() {
        let (plugin, _signals) = ConcurrentTestPlugin::new();
        let app = Arc::new(PluginApp::new(plugin));
        let (mut host_to_sdk_w, host_to_sdk_r) = tokio::io::duplex(64 * 1024);
        let (sdk_to_host_w, sdk_to_host_r) = tokio::io::duplex(64 * 1024);

        let runtime_task = tokio::spawn(run_with_io(
            app,
            BufReader::new(host_to_sdk_r),
            sdk_to_host_w,
        ));
        let mut sdk_reader = BufReader::new(sdk_to_host_r);

        let make_query = |id: u64, raw: &str| {
            let params = to_raw(&QueryParams {
                plugin_id: "com.example.concurrent".into(),
                ctx: PluginContext::new("trace-panic"),
                query: Query {
                    id: format!("q-{id}"),
                    raw_query: raw.into(),
                    search_term: raw.into(),
                    confirm: false,
                    is_paste: false,
                },
            })
            .unwrap();
            Message::Request(Request::new(id, plugin_methods::QUERY, Some(params)))
        };

        // 第 1 次 panic → 300ms 内返回 INTERNAL_ERROR
        write_sdk_frame(&mut host_to_sdk_w, &make_query(1, "panic")).await;
        let body = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            read_frame(&mut sdk_reader),
        )
        .await
        .expect("panic response within 300ms")
        .unwrap();
        match serde_json::from_slice::<Message>(&body).unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::Number(1));
                let err = resp.error.expect("must return error");
                assert_eq!(err.code, codes::INTERNAL_ERROR);
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 后续正常请求仍可服务
        write_sdk_frame(&mut host_to_sdk_w, &make_query(2, "ok")).await;
        let body = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            read_frame(&mut sdk_reader),
        )
        .await
        .expect("subsequent normal request should succeed")
        .unwrap();
        match serde_json::from_slice::<Message>(&body).unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::Number(2));
                assert!(resp.error.is_none());
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 5s 内连续再触发 2 次 panic（累计 3 次）→ 排空错误帧并触发受控退出
        write_sdk_frame(&mut host_to_sdk_w, &make_query(3, "panic")).await;
        let body3 = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            read_frame(&mut sdk_reader),
        )
        .await
        .expect("2nd panic response")
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<Message>(&body3).unwrap(),
            Message::Response(r) if r.error.as_ref().is_some_and(|e| e.code == codes::INTERNAL_ERROR)
        ));

        write_sdk_frame(&mut host_to_sdk_w, &make_query(4, "panic")).await;
        let body4 = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            read_frame(&mut sdk_reader),
        )
        .await
        .expect("3rd panic error frame must be flushed before controlled exit")
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<Message>(&body4).unwrap(),
            Message::Response(r) if r.error.as_ref().is_some_and(|e| e.code == codes::INTERNAL_ERROR)
        ));

        let exit_reason = tokio::time::timeout(std::time::Duration::from_millis(500), runtime_task)
            .await
            .expect("3 panics in 5s must trigger controlled exit")
            .unwrap();
        assert_eq!(exit_reason, RuntimeExitReason::PanicThresholdExceeded);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sdk_eof_fails_inflight_host_calls_and_exits_promptly() {
        let (plugin, signals) = ConcurrentTestPlugin::new();
        let entered_rx = signals.entered_rx;
        let locale_rx = signals.locale_rx;
        let app = Arc::new(PluginApp::new(plugin));
        let (mut host_to_sdk_w, host_to_sdk_r) = tokio::io::duplex(64 * 1024);
        let (sdk_to_host_w, sdk_to_host_r) = tokio::io::duplex(64 * 1024);

        let runtime_task = tokio::spawn(run_with_io(
            app,
            BufReader::new(host_to_sdk_r),
            sdk_to_host_w,
        ));
        let mut sdk_reader = BufReader::new(sdk_to_host_r);

        let params = to_raw(&QueryParams {
            plugin_id: "com.example.concurrent".into(),
            ctx: PluginContext::new("trace-eof"),
            query: Query {
                id: "q-eof".into(),
                raw_query: "host_locale".into(),
                search_term: "host_locale".into(),
                confirm: false,
                is_paste: false,
            },
        })
        .unwrap();
        write_sdk_frame(
            &mut host_to_sdk_w,
            &Message::Request(Request::new(1u64, plugin_methods::QUERY, Some(params))),
        )
        .await;

        tokio::time::timeout(std::time::Duration::from_millis(300), entered_rx)
            .await
            .expect("query should enter")
            .unwrap();

        // 确认插件已发出 host/i18n.get_locale 并正在 await pending_r
        let host_call_body = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            read_frame(&mut sdk_reader),
        )
        .await
        .expect("plugin should emit host/i18n.get_locale")
        .unwrap();
        match serde_json::from_slice::<Message>(&host_call_body).unwrap() {
            Message::Request(r) => {
                assert_eq!(r.method, hare_plugin_protocol::methods::host::GET_LOCALE);
            }
            other => panic!("expected host Request, got {other:?}"),
        }

        // 不回响应，直接关闭 stdin（EOF）
        let eof_start = std::time::Instant::now();
        drop(host_to_sdk_w);

        let locale_res = tokio::time::timeout(std::time::Duration::from_millis(300), locale_rx)
            .await
            .expect("host().get_locale() must fail promptly on stdin EOF")
            .unwrap();
        let err = locale_res.expect_err("host().get_locale() must return Err on EOF");
        assert_eq!(err, crate::host_proxy::HostError::TransportClosed);

        let reason = tokio::time::timeout(std::time::Duration::from_millis(500), runtime_task)
            .await
            .expect("runtime must exit in < 500ms on EOF")
            .unwrap();
        assert_eq!(reason, RuntimeExitReason::Eof);
        assert!(eof_start.elapsed() < std::time::Duration::from_millis(500));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sdk_semaphore_exhaustion_replies_busy_without_blocking_read_loop() {
        let (plugin, _signals) = ConcurrentTestPlugin::new();
        let app = Arc::new(PluginApp::new(plugin));
        let (mut host_to_sdk_w, host_to_sdk_r) = tokio::io::duplex(64 * 1024);
        let (sdk_to_host_w, sdk_to_host_r) = tokio::io::duplex(64 * 1024);

        let runtime_task = tokio::spawn(run_with_io(
            app,
            BufReader::new(host_to_sdk_r),
            sdk_to_host_w,
        ));
        let mut sdk_reader = BufReader::new(sdk_to_host_r);

        // 发送 16 个慢 query 占满常规池信号量
        for i in 1..=16u64 {
            let params = to_raw(&QueryParams {
                plugin_id: "com.example.concurrent".into(),
                ctx: PluginContext::new("trace-busy"),
                query: Query {
                    id: format!("q-{i}"),
                    raw_query: "slow".into(),
                    search_term: "slow".into(),
                    confirm: false,
                    is_paste: false,
                },
            })
            .unwrap();
            write_sdk_frame(
                &mut host_to_sdk_w,
                &Message::Request(Request::new(i, plugin_methods::QUERY, Some(params))),
            )
            .await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // 第 17 个常规请求立即收到 INTERNAL_ERROR，不阻塞 read_task
        let params17 = to_raw(&QueryParams {
            plugin_id: "com.example.concurrent".into(),
            ctx: PluginContext::new("trace-busy-17"),
            query: Query {
                id: "q-17".into(),
                raw_query: "ok".into(),
                search_term: "ok".into(),
                confirm: false,
                is_paste: false,
            },
        })
        .unwrap();
        write_sdk_frame(
            &mut host_to_sdk_w,
            &Message::Request(Request::new(17u64, plugin_methods::QUERY, Some(params17))),
        )
        .await;

        let body17 = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            read_frame(&mut sdk_reader),
        )
        .await
        .expect("17th normal request must fail immediately with busy error")
        .unwrap();
        match serde_json::from_slice::<Message>(&body17).unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::Number(17));
                let err = resp.error.expect("must return error");
                assert_eq!(err.code, codes::INTERNAL_ERROR);
                assert!(
                    err.message.contains("busy"),
                    "unexpected error: {}",
                    err.message
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 热路径信号量完全独立：此时 match_candidate 依然秒回
        let mc_params = to_raw(&MatchCandidateParams {
            plugin_id: "com.example.concurrent".into(),
            ctx: PluginContext::new("trace-hot"),
            request: CandidateMatchRequest {
                rule_id: "r1".into(),
                raw_query: "hot".into(),
                is_paste: false,
            },
        })
        .unwrap();
        write_sdk_frame(
            &mut host_to_sdk_w,
            &Message::Request(Request::new(
                99u64,
                plugin_methods::MATCH_CANDIDATE,
                Some(mc_params),
            )),
        )
        .await;
        let body99 = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            read_frame(&mut sdk_reader),
        )
        .await
        .expect("hot-path match_candidate must bypass normal pool exhaustion")
        .unwrap();
        match serde_json::from_slice::<Message>(&body99).unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::Number(99));
                assert!(resp.error.is_none());
            }
            other => panic!("expected Response, got {other:?}"),
        }

        drop(host_to_sdk_w);
        let reason = tokio::time::timeout(std::time::Duration::from_millis(500), runtime_task)
            .await
            .expect("EOF must abort slow tasks and exit in < 500ms")
            .unwrap();
        assert_eq!(reason, RuntimeExitReason::Eof);
    }

    #[test]
    fn redirect_stdout_to_stderr_isolates_protocol_pipe_from_println() {
        use std::io::Write;

        if std::env::var_os("HARE_SDK_REDIRECT_CHILD").is_some() {
            let mut proto_file = redirect_stdout_to_stderr()
                .expect("redirect_stdout_to_stderr must succeed in child process");
            println!("NOISE_FROM_PRINTLN");
            let _ = std::io::stdout().write_all(b"NOISE_FROM_STD_STDOUT\n");
            let _ = std::io::stdout().flush();
            proto_file
                .write_all(b"PROTOCOL_FRAME_ONLY\n")
                .expect("write protocol frame");
            proto_file.flush().expect("flush protocol frame");
            return;
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "runtime::tests::redirect_stdout_to_stderr_isolates_protocol_pipe_from_println",
                "--nocapture",
            ])
            .env("HARE_SDK_REDIRECT_CHILD", "1")
            .output()
            .expect("spawn child test process");
        assert!(
            output.status.success(),
            "child exited with {:?}, stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout_str.contains("PROTOCOL_FRAME_ONLY"),
            "stdout must carry protocol output, got: {stdout_str:?}"
        );
        assert!(
            !stdout_str.contains("NOISE_FROM_PRINTLN")
                && !stdout_str.contains("NOISE_FROM_STD_STDOUT"),
            "stdout must NOT contain redirected noise, got: {stdout_str:?}"
        );
        assert!(
            stderr_str.contains("NOISE_FROM_PRINTLN")
                && stderr_str.contains("NOISE_FROM_STD_STDOUT"),
            "stderr must capture redirected stdout noise, got: {stderr_str:?}"
        );
    }

    #[test]
    fn panic_tracker_sliding_window_expires_old_panics() {
        let tracker = PanicTracker::new();
        let t0 = Instant::now();
        assert!(!tracker.record_panic_at(t0));
        assert!(!tracker.record_panic_at(t0 + Duration::from_secs(1)));
        assert!(!tracker.exit_token.is_cancelled());

        // 超过 5 秒窗口后，t0 与 t0+1s 均应过期，第三次 panic 不触发退出
        assert!(!tracker.record_panic_at(t0 + Duration::from_secs(6) + Duration::from_millis(1)));
        assert!(!tracker.exit_token.is_cancelled());

        // 再在 5 秒窗口内补充两次（与 t0+6.001s 累计 3 次）触发受控退出
        assert!(!tracker.record_panic_at(t0 + Duration::from_secs(7)));
        assert!(tracker.record_panic_at(t0 + Duration::from_secs(8)));
        assert!(tracker.exit_token.is_cancelled());
    }

    #[tokio::test]
    async fn dispatch_routes_on_enabled_changed_and_shutdown_to_configurable_components() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct TrackingConfigurableDs {
            core: ComponentCore,
            enabled: Arc<AtomicBool>,
            shutdown_called: Arc<AtomicBool>,
        }

        #[async_trait]
        impl Configurable for TrackingConfigurableDs {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }

            async fn on_enabled_changed(&self, enabled: bool) {
                self.enabled.store(enabled, Ordering::SeqCst);
            }

            async fn shutdown(&self) {
                self.shutdown_called.store(true, Ordering::SeqCst);
            }
        }

        #[async_trait]
        impl DataSource for TrackingConfigurableDs {
            async fn fetch_candidates(&self) -> hare_plugin_api::CachedCandidateData {
                hare_plugin_api::CachedCandidateData::new()
            }
        }

        struct TrackingPlugin {
            core: ComponentCore,
            enabled: Arc<AtomicBool>,
            shutdown_called: Arc<AtomicBool>,
        }

        #[async_trait]
        impl Configurable for TrackingPlugin {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }

            async fn on_enabled_changed(&self, enabled: bool) {
                self.enabled.store(enabled, Ordering::SeqCst);
            }

            async fn shutdown(&self) {
                self.shutdown_called.store(true, Ordering::SeqCst);
            }
        }

        #[async_trait]
        impl Plugin for TrackingPlugin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<PluginHandle>>,
            ) -> Result<(), PluginError> {
                Ok(())
            }

            async fn query(
                &self,
                _ctx: &PluginContext,
                _query: &Query,
            ) -> Result<QueryResponse, PluginError> {
                Ok(QueryResponse::Empty)
            }

            async fn execute_action(
                &self,
                _ctx: &PluginContext,
                _action_id: &str,
                _payload: serde_json::Value,
            ) -> Result<(), PluginError> {
                Ok(())
            }
        }

        let plugin_enabled = Arc::new(AtomicBool::new(true));
        let plugin_shutdown = Arc::new(AtomicBool::new(false));
        let ds_enabled = Arc::new(AtomicBool::new(true));
        let ds_shutdown = Arc::new(AtomicBool::new(false));

        let app = PluginApp::new(TrackingPlugin {
            core: ComponentCore::new(
                "com.example.lifecycle.plugin".into(),
                "Plugin".into(),
                String::new(),
                ComponentType::Plugin,
                100,
            ),
            enabled: Arc::clone(&plugin_enabled),
            shutdown_called: Arc::clone(&plugin_shutdown),
        })
        .with_data_source(TrackingConfigurableDs {
            core: ComponentCore::new(
                "com.example.lifecycle.ds".into(),
                "DataSource".into(),
                String::new(),
                ComponentType::DataSource,
                50,
            ),
            enabled: Arc::clone(&ds_enabled),
            shutdown_called: Arc::clone(&ds_shutdown),
        });

        let toggle_params = to_raw(&OnEnabledChangedParams {
            component_id: "com.example.lifecycle.ds".into(),
            enabled: false,
        })
        .unwrap();
        dispatch(
            &app,
            plugin_methods::ON_ENABLED_CHANGED,
            Some(toggle_params.as_ref()),
        )
        .await
        .expect("plugin/on_enabled_changed should dispatch to DataSource");
        assert!(!ds_enabled.load(Ordering::SeqCst));
        assert!(plugin_enabled.load(Ordering::SeqCst));

        dispatch(&app, plugin_methods::SHUTDOWN, None)
            .await
            .expect("plugin/shutdown should succeed");
        assert!(plugin_shutdown.load(Ordering::SeqCst));
        assert!(ds_shutdown.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn sdk_sync_candidates_reassembles_chunks_and_enforces_cache_version() {
        struct StubEngine {
            core: ComponentCore,
        }
        impl Configurable for StubEngine {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl SearchEngine for StubEngine {
            async fn calculate_scores(
                &self,
                index: &CandidateIndex,
                query: &str,
            ) -> Vec<ScoredCandidate> {
                assert_eq!(index.version, 7);
                assert_eq!(index.entries.len(), 5_000);
                assert_eq!(index.entries[0].id, 1);
                assert_eq!(index.entries[4_999].id, 5_000);
                vec![ScoredCandidate {
                    candidate_id: index.entries[4_999].id,
                    score: if query == "app5000" { 99.0 } else { 1.0 },
                    detailed_score: Vec::new(),
                }]
            }
        }

        struct StubBooster {
            core: ComponentCore,
            recorded: Arc<std::sync::Mutex<Option<(CandidateId, u64)>>>,
        }
        impl Configurable for StubBooster {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl ScoreBooster for StubBooster {
            async fn record(
                &self,
                candidate_id: CandidateId,
                index: &CandidateIndex,
                _query: &str,
            ) {
                assert!(index.get(candidate_id).is_some());
                *self.recorded.lock().unwrap() = Some((candidate_id, index.version));
            }
            async fn boost(
                &self,
                candidates: &mut Vec<ScoredCandidate>,
                index: &CandidateIndex,
                _query: &str,
            ) {
                for cand in candidates.iter_mut() {
                    if index.get(cand.candidate_id).is_some() {
                        cand.score += 1.0;
                    }
                }
            }
        }

        let recorded = Arc::new(std::sync::Mutex::new(None));
        let app = PluginApp::new(StubMatchPlugin {
            core: ComponentCore::new(
                "com.example.sdk.search".into(),
                "SDK Search".into(),
                String::new(),
                ComponentType::Plugin,
                100,
            ),
        })
        .with_search_engine(StubEngine {
            core: ComponentCore::new(
                "com.example.sdk.engine".into(),
                "Engine".into(),
                String::new(),
                ComponentType::SearchEngine,
                10,
            ),
        })
        .with_score_booster(StubBooster {
            core: ComponentCore::new(
                "com.example.sdk.booster".into(),
                "Booster".into(),
                String::new(),
                ComponentType::ScoreBooster,
                10,
            ),
            recorded: Arc::clone(&recorded),
        });

        // 1. 同步前查询直接返回 CACHE_VERSION_MISMATCH (-32007)
        let calc_req = to_raw(&CalculateScoresParams {
            component_id: "com.example.sdk.engine".into(),
            cache_version: 7,
            query: "app5000".into(),
        })
        .unwrap();
        let err = dispatch(
            &app,
            plugin_methods::CALCULATE_SCORES,
            Some(calc_req.as_ref()),
        )
        .await
        .expect_err("未同步前必须返回 CACHE_VERSION_MISMATCH");
        assert_eq!(err.code, codes::CACHE_VERSION_MISMATCH);

        // 2. 分 3 片乱序送达 5,000 条记录（2/3 → 0/3 → 1/3）
        let all_entries: Vec<CandidateIndexEntry> = (1..=5_000u64)
            .map(|i| CandidateIndexEntry {
                id: i,
                name: format!("App {i}"),
                target: ExecutionTarget::Path(format!("C:\\app{i}.exe")),
                keywords: vec![format!("app{i}")],
                bias: 0.0,
            })
            .collect();
        for (chunk_idx, slice) in [
            (2u32, &all_entries[4_000..5_000]),
            (0u32, &all_entries[0..2_000]),
            (1u32, &all_entries[2_000..4_000]),
        ] {
            let sync_req = to_raw(&SyncCandidatesParams {
                version: 7,
                chunk_index: chunk_idx,
                total_chunks: 3,
                entries: slice.to_vec(),
            })
            .unwrap();
            dispatch(
                &app,
                plugin_methods::SYNC_CANDIDATES,
                Some(sync_req.as_ref()),
            )
            .await
            .expect("分片同步应成功");
        }

        // 3. 同步完成后版本 7 的引擎、增强器 boost 与 record 均成功
        let raw_scored = dispatch(
            &app,
            plugin_methods::CALCULATE_SCORES,
            Some(calc_req.as_ref()),
        )
        .await
        .expect("同步后 calculate_scores 应成功");
        let scored: Vec<ScoredCandidate> = parse_raw(raw_scored.as_deref()).unwrap();
        assert_eq!(scored.len(), 1);
        assert_eq!(scored[0].score, 99.0);

        let boost_req = to_raw(&BoosterBoostParams {
            component_id: "com.example.sdk.booster".into(),
            cache_version: 7,
            scored,
            query: "app5000".into(),
        })
        .unwrap();
        let raw_boosted = dispatch(
            &app,
            plugin_methods::BOOSTER_BOOST,
            Some(boost_req.as_ref()),
        )
        .await
        .expect("booster_boost 应成功");
        let boosted: Vec<ScoredCandidate> = parse_raw(raw_boosted.as_deref()).unwrap();
        assert_eq!(boosted[0].score, 100.0);

        let record_req = to_raw(&BoosterRecordParams {
            component_id: "com.example.sdk.booster".into(),
            cache_version: 7,
            candidate_id: 5_000,
            query: "app5000".into(),
        })
        .unwrap();
        dispatch(
            &app,
            plugin_methods::BOOSTER_RECORD,
            Some(record_req.as_ref()),
        )
        .await
        .expect("booster_record 应成功");
        assert_eq!(*recorded.lock().unwrap(), Some((5_000, 7)));

        // 4. 错误版本号仍返回 CACHE_VERSION_MISMATCH
        let stale_req = to_raw(&CalculateScoresParams {
            component_id: "com.example.sdk.engine".into(),
            cache_version: 6,
            query: "app5000".into(),
        })
        .unwrap();
        let stale_err = dispatch(
            &app,
            plugin_methods::CALCULATE_SCORES,
            Some(stale_req.as_ref()),
        )
        .await
        .expect_err("过期版本号必须返回 CACHE_VERSION_MISMATCH");
        assert_eq!(stale_err.code, codes::CACHE_VERSION_MISMATCH);
    }

    #[tokio::test]
    async fn sdk_dispatches_keyword_optimize_and_inject_batch() {
        use hare_plugin_api::services::IconRequest;
        use hare_plugin_api::{KeywordInputSource, SearchCandidate};

        struct StubOpt {
            core: ComponentCore,
        }
        impl Configurable for StubOpt {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl KeywordOptimizer for StubOpt {
            async fn optimize(&self, keyword: &str) -> Vec<String> {
                vec![format!("{keyword}-single")]
            }
            async fn optimize_batch(&self, keywords: &[String]) -> Vec<Vec<String>> {
                keywords
                    .iter()
                    .map(|k| vec![format!("{k}-batch")])
                    .collect()
            }
            fn get_priority(&self) -> u32 {
                10
            }
            fn input_source(&self) -> KeywordInputSource {
                KeywordInputSource::NormalizedBase
            }
        }

        struct StubDefaultInj {
            core: ComponentCore,
        }
        impl Configurable for StubDefaultInj {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl KeywordInjector for StubDefaultInj {
            async fn inject_keywords(&self, candidate: &SearchCandidate) -> Vec<String> {
                vec![format!("inj-{}", candidate.name)]
            }
        }

        let app = PluginApp::new(StubMatchPlugin {
            core: ComponentCore::new(
                "com.example.kw.plugin".into(),
                "KW Plugin".into(),
                String::new(),
                ComponentType::Plugin,
                100,
            ),
        })
        .with_keyword_optimizer(StubOpt {
            core: ComponentCore::new(
                "com.example.kw.opt".into(),
                "Opt".into(),
                String::new(),
                ComponentType::KeywordOptimizer,
                10,
            ),
        })
        .with_keyword_injector(StubDefaultInj {
            core: ComponentCore::new(
                "com.example.kw.inj".into(),
                "Inj".into(),
                String::new(),
                ComponentType::KeywordInjector,
                50,
            ),
        });

        let opt_req = to_raw(&KeywordOptimizeBatchParams {
            component_id: "com.example.kw.opt".into(),
            keywords: vec!["foo".into(), "bar".into()],
        })
        .unwrap();
        let opt_raw = dispatch(
            &app,
            plugin_methods::KEYWORD_OPTIMIZE_BATCH,
            Some(opt_req.as_ref()),
        )
        .await
        .expect("keyword_optimize_batch should succeed");
        let opt_res: Vec<Vec<String>> = parse_raw(opt_raw.as_deref()).unwrap();
        assert_eq!(opt_res, vec![vec!["foo-batch"], vec!["bar-batch"]]);

        let inj_req = to_raw(&KeywordInjectBatchParams {
            component_id: "com.example.kw.inj".into(),
            candidates: vec![
                SearchCandidate {
                    id: 1,
                    name: "Alpha".into(),
                    icon: IconRequest::Path(String::new()),
                    target: ExecutionTarget::Path("C:\\a.exe".into()),
                    keywords: Vec::new(),
                    bias: 0.0,
                    trigger_keywords: Vec::new(),
                },
                SearchCandidate {
                    id: 2,
                    name: "Beta".into(),
                    icon: IconRequest::Path(String::new()),
                    target: ExecutionTarget::Path("C:\\b.exe".into()),
                    keywords: Vec::new(),
                    bias: 0.0,
                    trigger_keywords: Vec::new(),
                },
            ],
        })
        .unwrap();
        let inj_raw = dispatch(
            &app,
            plugin_methods::KEYWORD_INJECT_BATCH,
            Some(inj_req.as_ref()),
        )
        .await
        .expect("keyword_inject_batch should succeed");
        let inj_res: Vec<Vec<String>> = parse_raw(inj_raw.as_deref()).unwrap();
        assert_eq!(inj_res, vec![vec!["inj-Alpha"], vec!["inj-Beta"]]);

        let missing_req = to_raw(&KeywordOptimizeBatchParams {
            component_id: "com.example.kw.inj".into(),
            keywords: vec!["x".into()],
        })
        .unwrap();
        let err = dispatch(
            &app,
            plugin_methods::KEYWORD_OPTIMIZE_BATCH,
            Some(missing_req.as_ref()),
        )
        .await
        .expect_err("wrong component kind must fail with METHOD_NOT_FOUND");
        assert_eq!(err.code, codes::METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn component_only_plugin_app_serves_data_source_without_main_plugin() {
        use hare_plugin_api::services::IconRequest;
        use hare_plugin_api::{CachedCandidateData, ExecutionTarget, SearchCandidate};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct OnlyDataSource {
            core: ComponentCore,
            enabled: Arc<AtomicBool>,
            shutdown_called: Arc<AtomicBool>,
        }

        #[async_trait]
        impl Configurable for OnlyDataSource {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }

            async fn on_enabled_changed(&self, enabled: bool) {
                self.enabled.store(enabled, Ordering::SeqCst);
            }

            async fn shutdown(&self) {
                self.shutdown_called.store(true, Ordering::SeqCst);
            }
        }

        #[async_trait]
        impl DataSource for OnlyDataSource {
            async fn fetch_candidates(&self) -> CachedCandidateData {
                let mut data = CachedCandidateData::new();
                data.add_candidate(SearchCandidate {
                    id: 1,
                    name: "Component Candidate".into(),
                    icon: IconRequest::Path(String::new()),
                    target: ExecutionTarget::Path("C:\\demo.exe".into()),
                    keywords: vec!["demo".into()],
                    bias: 1.0,
                    trigger_keywords: Vec::new(),
                });
                data
            }
        }

        let ds_enabled = Arc::new(AtomicBool::new(true));
        let ds_shutdown = Arc::new(AtomicBool::new(false));
        let hook_shutdown = Arc::new(AtomicBool::new(false));
        let hook_flag = Arc::clone(&hook_shutdown);

        let app = PluginApp::builder()
            .with_data_source(OnlyDataSource {
                core: ComponentCore::new(
                    "com.example.only.ds".into(),
                    "Only DS".into(),
                    "DataSource only".into(),
                    ComponentType::DataSource,
                    25,
                ),
                enabled: Arc::clone(&ds_enabled),
                shutdown_called: Arc::clone(&ds_shutdown),
            })
            .worker_threads(2)
            .max_concurrency(8)
            .on_shutdown(move || {
                hook_flag.store(true, Ordering::SeqCst);
            })
            .build();

        let raw_comps = dispatch(&app, plugin_methods::GET_COMPONENTS, None)
            .await
            .expect("GET_COMPONENTS should succeed without main Plugin");
        let comps: Vec<ComponentDescriptor> = parse_raw(raw_comps.as_deref()).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].component_id, "com.example.only.ds");
        assert!(matches!(comps[0].kind, ComponentKind::DataSource));

        let fetch_params = to_raw(&FetchCandidatesParams {
            component_id: "com.example.only.ds".into(),
        })
        .unwrap();
        let raw_fetch = dispatch(
            &app,
            plugin_methods::FETCH_CANDIDATES,
            Some(fetch_params.as_ref()),
        )
        .await
        .expect("FETCH_CANDIDATES should succeed");
        let fetched: FetchCandidatesResult = parse_raw(raw_fetch.as_deref()).unwrap();
        assert_eq!(fetched.candidates.len(), 1);
        assert_eq!(fetched.candidates[0].name, "Component Candidate");

        let toggle_params = to_raw(&OnEnabledChangedParams {
            component_id: "com.example.only.ds".into(),
            enabled: false,
        })
        .unwrap();
        dispatch(
            &app,
            plugin_methods::ON_ENABLED_CHANGED,
            Some(toggle_params.as_ref()),
        )
        .await
        .expect("ON_ENABLED_CHANGED should succeed");
        assert!(!ds_enabled.load(Ordering::SeqCst));

        let query_params = to_raw(&QueryParams {
            plugin_id: "com.example.only".into(),
            ctx: PluginContext::new("trace-no-plugin"),
            query: Query {
                id: "q1".into(),
                raw_query: "hi".into(),
                search_term: "hi".into(),
                confirm: false,
                is_paste: false,
            },
        })
        .unwrap();
        let err = dispatch(&app, plugin_methods::QUERY, Some(query_params.as_ref()))
            .await
            .expect_err("QUERY without main Plugin must fail with METHOD_NOT_FOUND");
        assert_eq!(err.code, codes::METHOD_NOT_FOUND);

        dispatch(&app, plugin_methods::SHUTDOWN, None)
            .await
            .expect("SHUTDOWN should succeed");
        assert!(ds_shutdown.load(Ordering::SeqCst));
        assert!(hook_shutdown.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dispatch_automatically_instruments_requests_with_trace_span() {
        struct TraceCheckPlugin {
            core: ComponentCore,
            observed_span_name: Arc<std::sync::Mutex<Option<String>>>,
        }

        impl Configurable for TraceCheckPlugin {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl Plugin for TraceCheckPlugin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<PluginHandle>>,
            ) -> Result<(), PluginError> {
                Ok(())
            }
            async fn query(
                &self,
                _ctx: &PluginContext,
                _query: &Query,
            ) -> Result<QueryResponse, PluginError> {
                *self.observed_span_name.lock().unwrap() = tracing::Span::current()
                    .metadata()
                    .map(|m| m.name().to_string());
                tracing::info!("inside traced query");
                Ok(QueryResponse::Empty)
            }
            async fn execute_action(
                &self,
                _ctx: &PluginContext,
                _action_id: &str,
                _payload: serde_json::Value,
            ) -> Result<(), PluginError> {
                Ok(())
            }
        }

        struct SpanCaptureLayer {
            trace_ids: Arc<std::sync::Mutex<Vec<String>>>,
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SpanCaptureLayer {
            fn on_new_span(
                &self,
                attrs: &tracing::span::Attributes<'_>,
                _id: &tracing::span::Id,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct TraceVisitor(Option<String>);
                impl tracing::field::Visit for TraceVisitor {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "trace_id" {
                            self.0 = Some(format!("{value:?}"));
                        }
                    }
                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        if field.name() == "trace_id" {
                            self.0 = Some(value.to_string());
                        }
                    }
                }
                let mut v = TraceVisitor(None);
                attrs.record(&mut v);
                if let Some(tid) = v.0 {
                    self.trace_ids.lock().unwrap().push(tid);
                }
            }
        }

        use tracing_subscriber::prelude::*;
        let observed = Arc::new(std::sync::Mutex::new(None));
        let trace_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = PluginApp::new(TraceCheckPlugin {
            core: ComponentCore::new(
                "com.example.trace".into(),
                "Trace".into(),
                String::new(),
                ComponentType::Plugin,
                100,
            ),
            observed_span_name: Arc::clone(&observed),
        });

        let subscriber = tracing_subscriber::Registry::default().with(SpanCaptureLayer {
            trace_ids: Arc::clone(&trace_ids),
        });

        let mut ctx = PluginContext::new("trace-auto-123");
        ctx.with_plugin_id("com.example.trace".into());
        ctx.with_query("q-99".into());
        let params = to_raw(&QueryParams {
            plugin_id: "com.example.trace".into(),
            ctx,
            query: Query {
                id: "q-99".into(),
                raw_query: "abc".into(),
                search_term: "abc".into(),
                confirm: false,
                is_paste: false,
            },
        })
        .unwrap();
        crate::logging::with_test_subscriber_async(
            subscriber,
            dispatch(&app, plugin_methods::QUERY, Some(params.as_ref())),
        )
        .await
        .expect("query should succeed");

        assert_eq!(observed.lock().unwrap().as_deref(), Some("plugin"));
        assert_eq!(*trace_ids.lock().unwrap(), vec!["trace-auto-123"]);
    }

    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn parallel_tests_can_scope_independent_mock_host_proxies() {
        use crate::host_proxy::MockHostProxy;
        use crate::runtime::with_host;

        let mock_a = MockHostProxy::new();
        mock_a.set_locale("zh-Hans");
        let mock_b = MockHostProxy::new();
        mock_b.set_locale("en-US");

        let (loc_a, loc_b) = tokio::join!(
            with_host(mock_a.host_proxy(), async {
                host().get_locale().await.unwrap()
            }),
            with_host(mock_b.host_proxy(), async {
                host().get_locale().await.unwrap()
            }),
        );
        assert_eq!(loc_a, "zh-Hans");
        assert_eq!(loc_b, "en-US");

        // Also test PluginApp::builder().with_host_proxy(...) + async on_shutdown hook in parallel
        struct LocaleQueryPlugin(ComponentCore);
        impl Configurable for LocaleQueryPlugin {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl Plugin for LocaleQueryPlugin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<PluginHandle>>,
            ) -> Result<(), PluginError> {
                Ok(())
            }
            async fn query(
                &self,
                _ctx: &PluginContext,
                _query: &Query,
            ) -> Result<QueryResponse, PluginError> {
                let loc = host()
                    .get_locale()
                    .await
                    .map_err(|e| PluginError::QueryFailed(e.to_string()))?;
                Ok(QueryResponse::CustomPanel {
                    panel_type: "locale".into(),
                    data: serde_json::Value::String(loc),
                    actions: Vec::new(),
                    keep_search_bar: false,
                })
            }
            async fn execute_action(
                &self,
                _ctx: &PluginContext,
                _action_id: &str,
                _payload: serde_json::Value,
            ) -> Result<(), PluginError> {
                Ok(())
            }
        }

        let async_shutdown_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let async_flag = Arc::clone(&async_shutdown_ran);
        let app = PluginApp::builder()
            .with_plugin(LocaleQueryPlugin(ComponentCore::new(
                "com.example.scoped".into(),
                "Scoped".into(),
                String::new(),
                ComponentType::Plugin,
                100,
            )))
            .with_host_proxy(mock_a.host_proxy())
            .on_shutdown(move || async move {
                tokio::task::yield_now().await;
                async_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .build();

        let q_params = to_raw(&QueryParams {
            plugin_id: "com.example.scoped".into(),
            ctx: PluginContext::new("trace-scoped"),
            query: Query {
                id: "q-s".into(),
                raw_query: "hi".into(),
                search_term: "hi".into(),
                confirm: false,
                is_paste: false,
            },
        })
        .unwrap();
        let raw_resp = dispatch(&app, plugin_methods::QUERY, Some(q_params.as_ref()))
            .await
            .expect("scoped query should succeed");
        let resp: QueryResponse = parse_raw(raw_resp.as_deref()).unwrap();
        match resp {
            QueryResponse::CustomPanel { data, .. } => {
                assert_eq!(data, serde_json::Value::String("zh-Hans".into()));
            }
            other => panic!("expected CustomPanel, got {other:?}"),
        }

        dispatch(&app, plugin_methods::SHUTDOWN, None)
            .await
            .expect("shutdown should succeed");
        assert!(async_shutdown_ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_dispatch_inside_run_with_io_sees_injected_host_proxy() {
        use crate::host_proxy::{HostError, HostTransport};
        use hare_plugin_api::services::hotkey::types::HotkeyEvent;
        use hare_plugin_protocol::jsonrpc::Notification;
        use hare_plugin_protocol::messages::{HotkeyEventParams, LogParams};
        use hare_plugin_protocol::methods::{event, host as host_methods};

        #[derive(Default)]
        struct CallbackTransport {
            logs: std::sync::Mutex<Vec<(String, String)>>,
            notify: tokio::sync::Notify,
        }

        #[async_trait]
        impl HostTransport for CallbackTransport {
            async fn send_request(
                &self,
                method: &str,
                _params: Option<Box<RawValue>>,
                _timeout: Duration,
            ) -> Result<Option<Box<RawValue>>, HostError> {
                match method {
                    host_methods::HOTKEY_SUBSCRIBE | host_methods::HOTKEY_UNSUBSCRIBE => Ok(None),
                    other => Err(HostError::MethodNotFound(other.to_string())),
                }
            }

            fn send_notification_no_wait(&self, method: &str, params: Option<Box<RawValue>>) {
                if method == host_methods::LOG
                    && let Ok(p) = parse_raw::<LogParams>(params.as_deref())
                {
                    self.logs.lock().unwrap().push((p.level, p.message));
                    self.notify.notify_waiters();
                }
            }
        }

        struct EventCallbackPlugin(ComponentCore);
        impl Configurable for EventCallbackPlugin {
            fn core(&self) -> &ComponentCore {
                &self.0
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }
        #[async_trait]
        impl Plugin for EventCallbackPlugin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<PluginHandle>>,
            ) -> Result<(), PluginError> {
                host()
                    .subscribe_hotkey(
                        "scoped-evt-k1",
                        hare_plugin_api::services::hotkey::types::HotkeyEventFilter::DoubleCtrl,
                        |_ev| {
                            // Runs synchronously inside read_handle -> events::dispatch:
                            // must resolve SCOPED_HOST_PROXY via host() rather than panicking.
                            host().log_no_wait("warn", "from-scoped-hotkey-callback");
                        },
                    )
                    .await
                    .map_err(|e| PluginError::InitFailed(e.to_string()))
            }

            async fn query(
                &self,
                _ctx: &PluginContext,
                _query: &Query,
            ) -> Result<QueryResponse, PluginError> {
                Ok(QueryResponse::Empty)
            }

            async fn execute_action(
                &self,
                _ctx: &PluginContext,
                _action_id: &str,
                _payload: serde_json::Value,
            ) -> Result<(), PluginError> {
                Ok(())
            }
        }

        let transport = Arc::new(CallbackTransport::default());
        let injected_proxy = Arc::new(HostProxy::from_transport(transport.clone()));
        let app = Arc::new(
            PluginApp::builder()
                .with_plugin(EventCallbackPlugin(ComponentCore::new(
                    "com.example.scoped-events".into(),
                    "Scoped Events".into(),
                    String::new(),
                    ComponentType::Plugin,
                    100,
                )))
                .with_host_proxy(Arc::clone(&injected_proxy))
                .build(),
        );

        let (mut host_to_sdk_w, host_to_sdk_r) = tokio::io::duplex(64 * 1024);
        let (sdk_to_host_w, sdk_to_host_r) = tokio::io::duplex(64 * 1024);

        let runtime_task = tokio::spawn(run_with_io(
            app,
            BufReader::new(host_to_sdk_r),
            sdk_to_host_w,
        ));
        let mut sdk_reader = BufReader::new(sdk_to_host_r);

        // 1. Trigger plugin/init so the plugin calls host().subscribe_hotkey(...).
        let init_params = to_raw(&InitParams {
            plugin_id: "com.example.scoped-events".into(),
            ctx: PluginContext::new("trace-init-scoped"),
        })
        .unwrap();
        write_sdk_frame(
            &mut host_to_sdk_w,
            &Message::Request(Request::new(1u64, plugin_methods::INIT, Some(init_params))),
        )
        .await;
        let init_body = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut sdk_reader))
            .await
            .expect("init response timeout")
            .unwrap();
        match serde_json::from_slice::<Message>(&init_body).unwrap() {
            Message::Response(resp) => {
                assert!(resp.error.is_none(), "init error: {:?}", resp.error)
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 2. Push plugin/hotkey.event to read_handle -> events::dispatch.
        let log_wait = transport.notify.notified();
        write_sdk_frame(
            &mut host_to_sdk_w,
            &Message::Notification(
                Notification::with_params(
                    event::HOTKEY_EVENT,
                    &HotkeyEventParams {
                        id: "scoped-evt-k1".into(),
                        event: HotkeyEvent::DoubleCtrl,
                    },
                )
                .unwrap(),
            ),
        )
        .await;

        tokio::time::timeout(Duration::from_secs(2), log_wait)
            .await
            .expect("hotkey callback must see injected host() and emit log_no_wait");
        let logs = transport.logs.lock().unwrap().clone();
        assert_eq!(
            logs,
            vec![(
                "warn".to_string(),
                "from-scoped-hotkey-callback".to_string()
            )]
        );

        let _ = injected_proxy.unsubscribe_hotkey("scoped-evt-k1").await;
        drop(host_to_sdk_w);
        let reason = tokio::time::timeout(Duration::from_secs(2), runtime_task)
            .await
            .expect("runtime exits on EOF")
            .unwrap();
        assert_eq!(reason, RuntimeExitReason::Eof);
    }

    /// 验证 `CALCULATE_SCORES` 与 `BOOSTER_BOOST` 归属热路径池；
    /// 验证 `send_response` 对超过 `MAX_FRAME_SIZE` 的响应自动降级为紧凑 `INTERNAL_ERROR`。
    #[tokio::test]
    async fn hot_path_includes_search_scoring_and_send_response_guards_oversized_payloads() {
        assert!(is_hot_path_method(plugin_methods::CALCULATE_SCORES));
        assert!(is_hot_path_method(plugin_methods::BOOSTER_BOOST));
        assert!(is_hot_path_method(plugin_methods::MATCH_QUERY));
        assert!(is_hot_path_method(plugin_methods::MATCH_CANDIDATE));
        assert!(is_hot_path_method(plugin_methods::INTERACTION_POLICY));
        assert!(!is_hot_path_method(plugin_methods::QUERY));

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        let huge_raw = to_raw(&"z".repeat(MAX_FRAME_SIZE + 64)).unwrap();
        send_response(&tx, Response::ok(RequestId::Number(99), Some(huge_raw))).await;

        let bytes = rx.recv().await.expect("应投递降级错误响应");
        assert!(bytes.len() <= MAX_FRAME_SIZE);
        match serde_json::from_slice::<Message>(&bytes).unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::Number(99));
                let err = resp.error.expect("超限响应必须被替换为错误响应");
                assert_eq!(err.code, codes::INTERNAL_ERROR);
            }
            other => panic!("期望 Response，实际: {other:?}"),
        }
    }

    /// 当常规请求池被慢请求完全占满时，`plugin/shutdown` 必须豁免信号量限制并正常执行 `on_shutdown` 钩子。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_bypasses_saturated_normal_semaphore_and_is_single_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct BlockingQueryPlugin {
            core: ComponentCore,
            entered: Arc<tokio::sync::Notify>,
            entered_count: Arc<AtomicUsize>,
        }

        impl Configurable for BlockingQueryPlugin {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
        }

        #[async_trait]
        impl Plugin for BlockingQueryPlugin {
            async fn init(
                &self,
                _ctx: &PluginContext,
                _handle: Option<Arc<PluginHandle>>,
            ) -> Result<(), PluginError> {
                Ok(())
            }
            async fn query(
                &self,
                _ctx: &PluginContext,
                _query: &Query,
            ) -> Result<QueryResponse, PluginError> {
                self.entered_count.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_waiters();
                std::future::pending::<()>().await;
                unreachable!()
            }
            async fn execute_action(
                &self,
                _ctx: &PluginContext,
                _action_id: &str,
                _payload: serde_json::Value,
            ) -> Result<(), PluginError> {
                Ok(())
            }
        }

        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_count = Arc::new(AtomicUsize::new(0));
        let shutdown_runs = Arc::new(AtomicUsize::new(0));
        let shutdown_runs_hook = Arc::clone(&shutdown_runs);

        // max_concurrency = 2，发 2 个挂起的 plugin/query 占满 normal_sem
        let app = Arc::new(
            PluginApp::builder()
                .with_plugin(BlockingQueryPlugin {
                    core: ComponentCore::new(
                        "com.example.shutdown-bypass".into(),
                        "ShutdownBypass".into(),
                        String::new(),
                        ComponentType::Plugin,
                        100,
                    ),
                    entered: Arc::clone(&entered),
                    entered_count: Arc::clone(&entered_count),
                })
                .max_concurrency(2)
                .with_host_proxy(Arc::new(HostProxy::new(
                    Arc::new(DashMap::new()),
                    mpsc::channel(8).0,
                )))
                .on_shutdown(move || {
                    shutdown_runs_hook.fetch_add(1, Ordering::SeqCst);
                })
                .build(),
        );

        let (mut host_to_sdk_w, host_to_sdk_r) = tokio::io::duplex(64 * 1024);
        let (sdk_to_host_w, sdk_to_host_r) = tokio::io::duplex(64 * 1024);
        let runtime_task = tokio::spawn(run_with_io(
            app,
            BufReader::new(host_to_sdk_r),
            sdk_to_host_w,
        ));
        let mut sdk_reader = BufReader::new(sdk_to_host_r);

        for req_id in [1u64, 2u64] {
            let params = to_raw(&QueryParams {
                plugin_id: "com.example.shutdown-bypass".into(),
                ctx: PluginContext::new(&format!("t-{req_id}")),
                query: Query {
                    id: format!("q-{req_id}"),
                    raw_query: "hang".into(),
                    search_term: "hang".into(),
                    confirm: false,
                    is_paste: false,
                },
            })
            .unwrap();
            write_sdk_frame(
                &mut host_to_sdk_w,
                &Message::Request(Request::new(req_id, plugin_methods::QUERY, Some(params))),
            )
            .await;
        }

        // 等待 2 个慢请求占满常规池
        tokio::time::timeout(Duration::from_secs(2), async {
            while entered_count.load(Ordering::SeqCst) < 2 {
                entered.notified().await;
            }
        })
        .await
        .expect("2 个阻塞 query 应已占满 normal_sem");

        // 发送第 1 次与第 2 次 plugin/shutdown：两者都应迅速收到 Ok，且 on_shutdown 钩子仅执行 1 次
        for sid in [10u64, 11u64] {
            write_sdk_frame(
                &mut host_to_sdk_w,
                &Message::Request(Request::new(sid, plugin_methods::SHUTDOWN, None)),
            )
            .await;
            let body = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut sdk_reader))
                .await
                .expect("plugin/shutdown 必须豁免信号量并立即响应")
                .unwrap();
            match serde_json::from_slice::<Message>(&body).unwrap() {
                Message::Response(resp) => {
                    assert_eq!(resp.id, RequestId::Number(sid));
                    assert!(
                        resp.error.is_none(),
                        "shutdown 不应返回 busy 错误: {:?}",
                        resp.error
                    );
                }
                other => panic!("expected Response, got {other:?}"),
            }
        }
        assert_eq!(shutdown_runs.load(Ordering::SeqCst), 1);

        drop(host_to_sdk_w);
        let reason = tokio::time::timeout(Duration::from_secs(2), runtime_task)
            .await
            .expect("runtime exits on EOF")
            .unwrap();
        assert_eq!(reason, RuntimeExitReason::Eof);
    }
}
