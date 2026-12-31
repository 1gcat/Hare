//! PluginHostCallHandler — 将插件的 `host/*` RPC 调用分发给插件句柄。
//! 注册的定时器到期与订阅事件经注入的 `PluginEventSink` 以 `plugin/*`
//! 通知推送给插件进程；通道在进程 spawn 后注入，卸载/崩溃前 detach 清理。

use crate::core::host::Host;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use parking_lot::Mutex;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use hare_plugin_api::services::focus_monitor::{FocusCallback, FocusEvent};
use hare_plugin_api::services::hotkey::types::{HotkeyCallback, HotkeyEvent};
use hare_plugin_api::services::installation_monitor::types::{
    InstallationCallback, InstallationEvent,
};
use hare_plugin_api::services::model::{
    ModelChatRequest, ModelEmbeddingRequest, ModelError, ModelKind, ModelSimilarityRequest,
    ModelStreamChunk,
};
use hare_plugin_api::services::parameter::types::ParameterSnapshot;
use hare_plugin_api::services::path::KnownPath;
use hare_plugin_api::services::theme::Theme;
use hare_plugin_api::services::timer::MIN_TIMER_INTERVAL;
use hare_plugin_api::services::timer::types::{TimerCallback, TimerId};
use hare_plugin_api::{HostApiError, PluginRuntimeState};
use hare_plugin_host::host_dispatch::{HostCallHandler, PluginEventSink};
use hare_plugin_protocol::codec::summarize_raw;
use hare_plugin_protocol::methods::{event, host};
use hare_plugin_protocol::{
    AppIconPathParams, AppLaunchParams, CacheCleanupParams, CacheDeleteParams, CacheGetParams,
    CachePutParams, ClipboardSetTextParams, FocusEventParams, FocusSubscribeParams,
    FocusUnsubscribeParams, HotkeyEventParams, HotkeySubscribeParams, HotkeyUnsubscribeParams,
    IconRequestParams, InstallationEventParams, InstallationSubscribeParams,
    InstallationUnsubscribeParams, JsonRpcError, LogParams, ModelInfoParams,
    ModelStreamCancelParams, ModelStreamChatParams, ModelStreamChunkEvent, NotifyParams,
    ParameterResolveParams, ParameterTemplateParams, PathLocalizedNamesParams,
    PathResolveLnkParams, PathResolveParams, PluginPermission, RawValue, ResourceDeleteParams,
    ResourceGetParams, ResourceListParams, ResourcePutParams, ResourceUploadParams,
    SdkConfigUpdateParams, ShellExecuteCommandParams, ShellExecuteElevationParams,
    ShellOpenFolderParams, ShellOpenParams, TimerCancelAllParams, TimerCancelParams,
    TimerFiredParams, TimerSetIntervalParams, TimerSetTimeoutParams, WindowActivateByProcessParams,
    WindowActivateByTitleParams, WindowActivateParams, codes, parse_raw, to_raw,
};

use crate::core::i18n::I18nManager;
use crate::sdk::HostApi;

/// 单插件允许同时处于活跃状态的定时器上限（`set_timeout` + `set_interval`）。
const MAX_ACTIVE_TIMERS_PER_PLUGIN: usize = 32;
/// 单插件每个事件族（`hotkey` / `installation` / `focus`）允许的最大订阅数量。
const MAX_SUBSCRIPTIONS_PER_FAMILY: usize = 16;
/// 桌面通知令牌桶突发容量（短时间内最多连续发送 3 条）。
const NOTIFY_BURST_CAPACITY: u32 = 3;
/// 桌面通知令牌补充周期（每 5 秒补充 1 条）。
const NOTIFY_REFILL_INTERVAL: Duration = Duration::from_secs(5);
/// 插件 `host/log` 令牌桶突发容量（短时间内最多连续写入 30 条）。
const LOG_BURST_CAPACITY: u32 = 30;
/// 插件 `host/log` 令牌补充周期（每 200ms 补充 1 条，持续速率 5 条/秒）。
const LOG_REFILL_INTERVAL: Duration = Duration::from_millis(200);
/// 插件 `host/log` 单条消息写入宿主主日志的最大字节数（4 KiB，超出按 UTF-8 边界截断）。
const MAX_PLUGIN_LOG_MESSAGE_BYTES: usize = 4 * 1024;
/// 单插件并发 `host/model.*` 调用许可上限。
const MAX_CONCURRENT_MODEL_CALLS: usize = 4;

/// 当前会话系统参数快照提供器类型（在 `host/parameter.resolve` 省略快照时读取实时会话上下文）。
pub(crate) type SnapshotProvider = Arc<dyn Fn() -> ParameterSnapshot + Send + Sync>;

/// 事件订阅族枚举（仅限本文件 `host_handler.rs` 内使用）。
///
/// 统一参数化 `hotkey` / `installation` / `focus` 三族订阅的配额校验、注册提交与退订清理。
#[derive(Clone, Copy)]
enum SubscriptionFamily {
    /// 按键事件订阅族（`host/hotkey.subscribe`）。
    Hotkey,
    /// 安装监控事件订阅族（`host/installation.subscribe`）。
    Installation,
    /// 窗口焦点变化事件订阅族（`host/focus.subscribe`）。
    Focus,
}

/// 本处理器为单个插件登记的订阅 ID 集合（按事件族分组，仅限本文件 `host_handler.rs` 内使用）。
///
/// 与 `event_sink`、`generation`、`timers` 共享同一状态锁，保证注册/退订与 `detach_event_sink` 间无 TOCTOU。
#[derive(Default)]
struct Subscriptions {
    /// 已注册的按键事件订阅 ID（未前缀化的插件内 ID）。
    hotkey: BTreeSet<String>,
    /// 已注册的安装监控订阅 ID（未前缀化的插件内 ID）。
    installation: BTreeSet<String>,
    /// 已注册的窗口焦点订阅 ID（未前缀化的插件内 ID）。
    focus: BTreeSet<String>,
    /// 按键事件订阅族注册中的预占位计数（防止锁外注册期间并发越过 16 上限）。
    pending_hotkey: usize,
    /// 安装监控订阅族注册中的预占位计数。
    pending_installation: usize,
    /// 窗口焦点订阅族注册中的预占位计数。
    pending_focus: usize,
}

impl Subscriptions {
    /// 获取指定事件族的订阅 ID 集合与在途预占位计数可变引用。
    fn family_mut(&mut self, family: SubscriptionFamily) -> (&mut BTreeSet<String>, &mut usize) {
        match family {
            SubscriptionFamily::Hotkey => (&mut self.hotkey, &mut self.pending_hotkey),
            SubscriptionFamily::Installation => {
                (&mut self.installation, &mut self.pending_installation)
            }
            SubscriptionFamily::Focus => (&mut self.focus, &mut self.pending_focus),
        }
    }
}

/// 事件订阅预占位提交结果（仅限本文件 `host_handler.rs` 内使用）。
///
/// 区分同代际提交成功、跨代际需安全注销回调与已被新代际同名订阅覆盖三种结局，
/// 防止旧代际回滚误删新代际已生效的回调。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubscriptionCommitResult {
    /// 同代际且推送通道在线，订阅 ID 已写入活跃集合。
    Committed,
    /// 通道已关闭或代际已推进，且活跃集合中不存在新代际同名订阅，可安全注销回调。
    StaleNeedUnregister,
    /// 通道代际已推进且新代际已重新登记同名订阅，严禁调用 `unregister_*_callback` 误删新回调。
    StaleSupersededByNewer,
}

/// 事件订阅注册预占位 RAII 守卫（仅限本文件 `host_handler.rs` 内使用）。
///
/// 镜像 `TimerReservationGuard`：确保任意提前返回、panic 或 Future 取消时稳定回滚 `pending_*` 计数；
/// 并携带预占位时的单调通道 `reg_gen`，在提交阶段精确识别跨 `detach` / `attach` 的过期注册。
struct SubscriptionReservationGuard<'a> {
    /// 指向所属处理器 `sink_state` 互斥锁的引用。
    sink_state: &'a Mutex<SinkState>,
    /// 本次预占位所属的事件订阅族。
    family: SubscriptionFamily,
    /// 预占位发生时观测到的单调推送通道代际号。
    reg_gen: u64,
    /// 守卫是否仍持有未结算的预占位（调用 `finish` 后置 `false`）。
    armed: bool,
}

impl SubscriptionReservationGuard<'_> {
    /// 消费守卫并结算预占位：扣减对应事件族 `pending` 计数，仅当通道代际匹配且通道在线时提交 `sub_id`。
    ///
    /// 参数：`sub_id` - 插件内订阅 ID。
    /// 返回：提交或回滚策略 [`SubscriptionCommitResult`]。
    fn finish(mut self, sub_id: String) -> SubscriptionCommitResult {
        self.armed = false;
        let mut state = self.sink_state.lock();
        let valid = state.generation == self.reg_gen && state.event_sink.is_some();
        let (set, pending) = state.subscriptions.family_mut(self.family);
        *pending = pending.saturating_sub(1);
        if valid {
            set.insert(sub_id);
            SubscriptionCommitResult::Committed
        } else if set.contains(&sub_id) {
            SubscriptionCommitResult::StaleSupersededByNewer
        } else {
            SubscriptionCommitResult::StaleNeedUnregister
        }
    }
}

impl Drop for SubscriptionReservationGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.sink_state.lock();
            let (_, pending) = state.subscriptions.family_mut(self.family);
            *pending = pending.saturating_sub(1);
        }
    }
}

/// 单个插件的活跃定时器配额状态（仅限本文件 `host_handler.rs` 内使用）。
///
/// 由 `SinkState` 同一把短锁守护，防止创建、一次性触发、取消与 `detach_event_sink` 间计数漂移。
#[derive(Default)]
struct TimerTracker {
    /// 已提交且尚未触发或取消的活跃定时器 ID 集合。
    active: HashSet<TimerId>,
    /// 正在 `TimerManager::set_timer_with_id().await` 途中的预占位计数（防止并发突破 32 上限）。
    pending: usize,
    /// 在 `set_timeout` 返回前即已同步触发的定时器 ID，避免提交时重复入集造成配额泄漏。
    early_fired: HashSet<TimerId>,
    /// 批量取消（`host/timer.cancel_all`）单调代际号，每次批量取消开始时递增，用于回滚跨越取消的在途创建。
    cancel_all_gen: u64,
    /// 当前正在执行 `handle.cancel_all_timers().await` 的在途次数，防止新创建落入取消遍历期造成计数脱节。
    cancel_all_in_flight: usize,
}

impl TimerTracker {
    /// 返回当前已占用的定时器配额总数（已激活 + 在途预占位）。
    fn occupied(&self) -> usize {
        self.active.len().saturating_add(self.pending)
    }
}

/// 批量取消定时器 RAII 守卫（仅限本文件 `host_handler.rs` 内使用）。
///
/// 进入 `host/timer.cancel_all` 时递增 `cancel_all_gen` 与 `cancel_all_in_flight` 并清空 `active`，
/// 确保即使取消 Future 被取消或返回错误，退出作用域时也能稳定恢复在途计数。
struct CancelAllGuard<'a> {
    /// 指向所属处理器 `sink_state` 互斥锁的引用。
    sink_state: &'a Mutex<SinkState>,
}

impl Drop for CancelAllGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.sink_state.lock();
        state.timers.cancel_all_in_flight = state.timers.cancel_all_in_flight.saturating_sub(1);
    }
}

/// 定时器注册预占位 RAII 守卫（仅限本文件 `host_handler.rs` 内使用）。
///
/// 保证异步创建过程中出错、代际变更或 Future 被取消时，预占位计数一定回滚。
struct TimerReservationGuard<'a> {
    /// 指向所属处理器 `sink_state` 互斥锁的引用。
    sink_state: &'a Mutex<SinkState>,
    /// 守卫是否仍持有未提交的预占位（`finish` 后置 `false`）。
    armed: bool,
}

impl<'a> TimerReservationGuard<'a> {
    /// 消费守卫并提交或回滚：扣减 `pending`，仅当通道代际与 `cancel_all_gen` 均匹配且通道在线时记入 `active`。
    fn finish(mut self, reg_gen: u64, reg_cancel_gen: u64, created_id: Option<TimerId>) -> bool {
        self.armed = false;
        let mut state = self.sink_state.lock();
        state.timers.pending = state.timers.pending.saturating_sub(1);
        let committed = match created_id {
            Some(id)
                if state.generation == reg_gen
                    && state.timers.cancel_all_gen == reg_cancel_gen
                    && state.event_sink.is_some() =>
            {
                if !state.timers.early_fired.remove(&id) {
                    state.timers.active.insert(id);
                }
                true
            }
            _ => false,
        };
        if state.timers.pending == 0 {
            state.timers.early_fired.clear();
        }
        committed
    }
}

impl Drop for TimerReservationGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.sink_state.lock();
            state.timers.pending = state.timers.pending.saturating_sub(1);
            if state.timers.pending == 0 {
                state.timers.early_fired.clear();
            }
        }
    }
}

/// 通用固定速率令牌桶（仅限本文件 `host_handler.rs` 内使用）。
///
/// 复用于 `host/notify`（突发 3 条、持续 1 条 / 5 秒）与 `host/log`（突发 30 条、持续 5 条 / 秒）；
/// 由外层短同步 `Mutex` 提供内部可变性，绝不跨 `.await` 持有。
struct TokenBucket {
    /// 令牌桶突发上限（至少 1）。
    capacity: u32,
    /// 补充 1 个令牌的时间周期（非零）。
    refill_interval: Duration,
    /// 当前可用令牌数（范围 `0..=capacity`）。
    tokens: u32,
    /// 上次令牌更新基准时刻；从满桶首次扣减时重置为当前时刻以精确按周期补充。
    last_refill: Instant,
}

impl TokenBucket {
    /// 在指定基准时刻创建满桶状态。
    fn with_start(capacity: u32, refill_interval: Duration, now: Instant) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            refill_interval: refill_interval.max(Duration::from_nanos(1)),
            tokens: capacity,
            last_refill: now,
        }
    }

    /// 以当前时刻创建满桶状态。
    fn new(capacity: u32, refill_interval: Duration) -> Self {
        Self::with_start(capacity, refill_interval, Instant::now())
    }

    /// 尝试消耗 1 个令牌；按 `now` 计算补充后无可用令牌时返回 `false`。
    fn try_acquire(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_refill);
        let interval_ns = self.refill_interval.as_nanos();
        let gained_u128 = elapsed.as_nanos() / interval_ns;
        if gained_u128 > 0 {
            let capped = gained_u128.min(self.capacity as u128) as u32;
            self.tokens = self.tokens.saturating_add(capped).min(self.capacity);
            if self.tokens == self.capacity {
                self.last_refill = now;
            } else if let Ok(gained_u32) = u32::try_from(gained_u128) {
                self.last_refill += self.refill_interval.saturating_mul(gained_u32);
            } else {
                self.last_refill = now;
            }
        }
        if self.tokens == 0 {
            return false;
        }
        if self.tokens == self.capacity {
            // 从满桶首次扣减时重置计时起点，保证此后严格按周期补充。
            self.last_refill = now;
        }
        self.tokens -= 1;
        true
    }
}

/// 插件 `host/log` 速率限制与超频抑制计数器（仅限本文件 `host_handler.rs` 内使用）。
///
/// 防止异常第三方插件通过 `host/log` 无限刷爆宿主主日志；被抑制期间累计丢弃条数，
/// 恢复放行时一次性返回并清零，由调用方追加汇总告警。
struct LogRateLimiter {
    /// 底层速率令牌桶。
    bucket: TokenBucket,
    /// 自上次成功放行以来因超频被静默抑制的日志条数。
    suppressed: u64,
}

impl LogRateLimiter {
    /// 创建默认配置（突发 30 条、持续 5 条/秒）的日志限流器。
    fn new() -> Self {
        Self::with_start(LOG_BURST_CAPACITY, LOG_REFILL_INTERVAL, Instant::now())
    }

    /// 在指定基准时刻创建日志限流器（供 `new` 与单元测试使用）。
    fn with_start(capacity: u32, refill_interval: Duration, now: Instant) -> Self {
        Self {
            bucket: TokenBucket::with_start(capacity, refill_interval, now),
            suppressed: 0,
        }
    }

    /// 尝试放行一条日志；允许时返回 `Some(期间累计抑制条数)` 并清零计数，超频时累加抑制计数并返回 `None`。
    fn acquire(&mut self, now: Instant) -> Option<u64> {
        if self.bucket.try_acquire(now) {
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }
}

/// 按 UTF-8 安全字符边界截断过长的插件日志文本；未超限时零拷贝返回借用切片。
///
/// 参数：`message` - 插件上报的原始日志消息；`max_bytes` - 允许保留的最大原文字节数。
/// 返回：未超限时返回 `Cow::Borrowed(message)`，超限时返回截断并附带原长度标记的 `Cow::Owned`。
fn truncate_plugin_log_message(message: &str, max_bytes: usize) -> Cow<'_, str> {
    if message.len() <= max_bytes {
        return Cow::Borrowed(message);
    }
    let mut end = max_bytes.min(message.len());
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!(
        "{}…[已截断，原长 {} 字节]",
        &message[..end],
        message.len()
    ))
}

/// 跨进程模型流清理守卫（仅限本文件 `host_handler.rs` 内使用）。
///
/// 无论模型流正常结束、上游出错、主动取消、`detach_event_sink` 或慢消费中断，
/// 离开作用域时均按唯一 `token` 精确摘除活跃流表项，防止并发复用同名 `stream_id` 时误删新流。
struct ModelStreamCleanupGuard {
    /// 指向所属处理器 `sink_state` 状态锁。
    sink_state: Arc<Mutex<SinkState>>,
    /// 当前流的插件侧标识。
    stream_id: String,
    /// 本次注册的单调代际令牌。
    token: u64,
}

impl Drop for ModelStreamCleanupGuard {
    fn drop(&mut self) {
        let mut state = self.sink_state.lock();
        if state
            .active_model_streams
            .get(&self.stream_id)
            .is_some_and(|(token, _)| *token == self.token)
        {
            state.active_model_streams.remove(&self.stream_id);
        }
    }
}

/// 等待跨进程模型流取消信号变为 `true`（或取消发送端被提前释放）。
async fn wait_stream_cancel(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel.borrow_and_update() {
        return;
    }
    loop {
        if cancel.changed().await.is_err() {
            return;
        }
        if *cancel.borrow_and_update() {
            return;
        }
    }
}

/// 事件推送通道、通道代际、订阅集合、定时器配额与活跃模型流的联合状态（仅限本文件 `host_handler.rs` 内使用）。
///
/// 单一短同步锁守护全部状态不变式：每次 `attach_event_sink` / `detach_event_sink` 递增 `generation`，
/// 任何跨 `.await` 或调用外部注册表的定时器/订阅/流式操作在提交前核对 `generation` 未变，
/// 否则当场回滚刚创建的句柄并拒绝请求。
#[derive(Default)]
struct SinkState {
    /// 当前绑定的事件推送通道；`None` 表示插件进程未运行或已卸载。
    event_sink: Option<Arc<dyn PluginEventSink>>,
    /// 推送通道单调代际号，每次 `attach` / `detach` 递增以识别在途 TOCTOU 竞态。
    generation: u64,
    /// 已登记订阅 ID 与在途预占位状态。
    subscriptions: Subscriptions,
    /// 活跃定时器配额与在途预占位状态。
    timers: TimerTracker,
    /// 进行中的跨进程模型流取消表（`stream_id` → `(单调令牌, 取消信号发送端)`）。
    active_model_streams: HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>,
    /// 活跃模型流单调令牌分配器。
    next_stream_token: u64,
}

/// 将插件的 `host/*` RPC 调用分发给本地的 `PluginHandle`。
///
/// 由 `PluginManager::load_single_plugin` 构造并注入 `plugin-host`；
/// 负责按加载期冻结的 `manifest.toml` `[permissions]` 实施默认拒绝门控、
/// 强制执行单插件资源配额，并将同步阻塞的系统调用卸载到进程级 blocking 线程池。
pub(crate) struct PluginHostCallHandler {
    /// 宿主能力执行节点（按 `plugin_id` 解析绑定句柄）。
    pub(crate) host_api: Arc<HostApi>,
    /// 插件唯一标识（反域名格式）。
    pub(crate) plugin_id: String,
    /// 清单声明的插件名称（用于桌面通知标题来源归属，绝不采信进程自报）。
    plugin_name: String,
    /// 宿主窗口与桌面通知端口；`None` 表示无 UI 测试或无窗口环境。
    pub(crate) host: Option<Arc<dyn Host>>,
    /// 后端翻译服务（`host/i18n.get_locale` 查询当前语言）。
    pub(crate) i18n: Arc<I18nManager>,
    /// 加载期从 `manifest.toml` `[permissions].allow` 冻结的授权集（缺失时为空集，默认全拒绝）。
    granted_permissions: HashSet<PluginPermission>,
    /// 实时会话系统参数快照提供器；`None` 时 `host/parameter.resolve` 退回空快照。
    snapshot_provider: Option<SnapshotProvider>,
    /// 事件推送通道、代际号、订阅登记表与定时器配额的联合状态锁（使用 `Arc` 以便一次性定时器回调弱引用清理，绝不跨 `.await` 持有）。
    sink_state: Arc<Mutex<SinkState>>,
    /// 桌面通知令牌桶（使用 `Mutex` 串行化令牌扣减与补充，绝不跨 `.await` 持有）。
    notify_bucket: Mutex<TokenBucket>,
    /// 插件 `host/log` 限流与抑制状态锁（仅在日志入口短暂加锁，绝不跨 `.await` 持有）。
    log_limiter: Mutex<LogRateLimiter>,
    /// 单插件并发 `host/model.*` 调用信号量（容量 4，使用 `try_acquire_owned` 即时限流）。
    model_semaphore: Arc<tokio::sync::Semaphore>,
}

impl PluginHostCallHandler {
    /// 构造分发处理器（事件推送通道由 plugin-host 在 spawn 后注入）。
    ///
    /// 参数：`host_api` - 宿主执行节点；`plugin_id` - 插件 ID；`plugin_name` - 清单展示名；
    ///       `host` - 通知等宿主能力（`None` 表示无 UI 环境）；`i18n` - 语言查询服务；
    ///       `granted_permissions` - 加载期冻结的高危权限集；`snapshot_provider` - 会话参数快照提供器。
    /// 返回：尚未绑定推送通道的处理器。
    pub(crate) fn new(
        host_api: Arc<HostApi>,
        plugin_id: String,
        plugin_name: String,
        host: Option<Arc<dyn Host>>,
        i18n: Arc<I18nManager>,
        granted_permissions: HashSet<PluginPermission>,
        snapshot_provider: Option<SnapshotProvider>,
    ) -> Self {
        let display_name = if plugin_name.trim().is_empty() {
            plugin_id.clone()
        } else {
            plugin_name
        };
        Self {
            host_api,
            plugin_id,
            plugin_name: display_name,
            host,
            i18n,
            granted_permissions,
            snapshot_provider,
            sink_state: Arc::new(Mutex::new(SinkState::default())),
            notify_bucket: Mutex::new(TokenBucket::new(
                NOTIFY_BURST_CAPACITY,
                NOTIFY_REFILL_INTERVAL,
            )),
            log_limiter: Mutex::new(LogRateLimiter::new()),
            model_semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_MODEL_CALLS)),
        }
    }

    /// 校验当前插件是否已获授指定高危权限；未授权时记安全告警并返回 `codes::PERMISSION_DENIED`。
    /// 参数：`perm` - 所需权限；`method` - 触发校验的 `host/*` 方法名。
    fn require_permission(&self, perm: PluginPermission, method: &str) -> Result<(), JsonRpcError> {
        if self.granted_permissions.contains(&perm) {
            return Ok(());
        }
        tracing::warn!(
            plugin_id = %self.plugin_id,
            permission = ?perm,
            method = %method,
            "安全拦截: 插件尝试调用未在 manifest [permissions] 声明的高危宿主能力"
        );
        Err(JsonRpcError::new(
            codes::PERMISSION_DENIED,
            format!(
                "插件 {} 未声明权限 {:?}，拒绝调用 {}",
                self.plugin_id, perm, method
            ),
        ))
    }

    /// 尝试立即获取一个并发模型调用许可；满 4 个在途调用时立即返回 `codes::QUOTA_EXCEEDED`。
    fn acquire_model_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, JsonRpcError> {
        self.model_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                JsonRpcError::new(
                    codes::QUOTA_EXCEEDED,
                    format!("并发模型调用数量已达上限 ({MAX_CONCURRENT_MODEL_CALLS})"),
                )
            })
    }

    /// 在短锁内校验推送通道、非并发批量取消窗口与定时器配额（≤ 32）并登记在途预占位守卫。
    /// 返回：`(sink, reg_gen, reg_cancel_gen, guard)`；通道未就绪或并发全部取消返回 `PLUGIN_ERROR`，超配额返回 `QUOTA_EXCEEDED`。
    fn reserve_timer_slot(
        &self,
    ) -> Result<
        (
            Arc<dyn PluginEventSink>,
            u64,
            u64,
            TimerReservationGuard<'_>,
        ),
        JsonRpcError,
    > {
        let mut state = self.sink_state.lock();
        let sink = state.event_sink.clone().ok_or_else(|| {
            JsonRpcError::new(codes::PLUGIN_ERROR, "事件推送通道未就绪（插件进程未运行）")
        })?;
        if state.timers.cancel_all_in_flight > 0 {
            return Err(JsonRpcError::new(
                codes::PLUGIN_ERROR,
                "正在批量取消定时器，本次定时器创建已拒绝",
            ));
        }
        if state.timers.occupied() >= MAX_ACTIVE_TIMERS_PER_PLUGIN {
            return Err(JsonRpcError::new(
                codes::QUOTA_EXCEEDED,
                format!("活跃定时器数量已达上限 ({MAX_ACTIVE_TIMERS_PER_PLUGIN})"),
            ));
        }
        state.timers.pending = state.timers.pending.saturating_add(1);
        let reg_gen = state.generation;
        let reg_cancel_gen = state.timers.cancel_all_gen;
        drop(state);
        Ok((
            sink,
            reg_gen,
            reg_cancel_gen,
            TimerReservationGuard {
                sink_state: &self.sink_state,
                armed: true,
            },
        ))
    }

    /// 进入批量取消阶段：原子递增 `cancel_all_gen` 与 `cancel_all_in_flight` 并清空 `active`。
    fn begin_cancel_all(&self) -> CancelAllGuard<'_> {
        let mut state = self.sink_state.lock();
        state.timers.cancel_all_gen = state.timers.cancel_all_gen.wrapping_add(1);
        state.timers.cancel_all_in_flight = state.timers.cancel_all_in_flight.saturating_add(1);
        state.timers.active.clear();
        drop(state);
        CancelAllGuard {
            sink_state: &self.sink_state,
        }
    }

    /// 在短锁内校验推送通道与事件族订阅配额（每族 ≤ 16）并登记 RAII 预占位守卫。
    /// 参数：`family` - 事件订阅族；`sub_id` - 插件内订阅 ID。
    /// 返回：已注入且未超限时返回 `(sink, guard)`；否则返回 `PLUGIN_ERROR` 或 `QUOTA_EXCEEDED`。
    fn reserve_subscription(
        &self,
        family: SubscriptionFamily,
        sub_id: &str,
    ) -> Result<(Arc<dyn PluginEventSink>, SubscriptionReservationGuard<'_>), JsonRpcError> {
        let mut state = self.sink_state.lock();
        let sink = state.event_sink.clone().ok_or_else(|| {
            JsonRpcError::new(codes::PLUGIN_ERROR, "事件推送通道未就绪（插件进程未运行）")
        })?;
        let reg_gen = state.generation;
        let (set, pending) = state.subscriptions.family_mut(family);
        if !set.contains(sub_id)
            && set.len().saturating_add(*pending) >= MAX_SUBSCRIPTIONS_PER_FAMILY
        {
            return Err(JsonRpcError::new(
                codes::QUOTA_EXCEEDED,
                format!("该事件族订阅数量已达上限 ({MAX_SUBSCRIPTIONS_PER_FAMILY})"),
            ));
        }
        *pending = pending.saturating_add(1);
        drop(state);
        Ok((
            sink,
            SubscriptionReservationGuard {
                sink_state: &self.sink_state,
                family,
                reg_gen,
                armed: true,
            },
        ))
    }

    /// 退订指定事件族的订阅 ID。
    fn remove_subscription(&self, family: SubscriptionFamily, sub_id: &str) {
        let mut state = self.sink_state.lock();
        let (set, _) = state.subscriptions.family_mut(family);
        set.remove(sub_id);
    }

    /// 构造一次性/重复定时器的到期回调：把 `plugin/timer.fired` 推给本插件进程。
    /// 参数：`sink` - 推送通道；`sink_state` - 弱引用状态锁（一次性定时器触发时即时释放配额）；
    ///       `is_oneshot` - `true` 时触发后从 `timers.active` 摘除。
    /// 返回：推送事件到注册时刻通道的定时器回调。
    fn timer_callback(
        sink: Arc<dyn PluginEventSink>,
        sink_state: Weak<Mutex<SinkState>>,
        is_oneshot: bool,
    ) -> TimerCallback {
        Arc::new(move |id: TimerId| {
            if is_oneshot && let Some(state_arc) = sink_state.upgrade() {
                let mut state = state_arc.lock();
                if !state.timers.active.remove(&id) && state.timers.pending > 0 {
                    state.timers.early_fired.insert(id);
                }
            }
            match to_raw(&TimerFiredParams { id: id.value() }) {
                Ok(payload) => sink.notify(event::TIMER_FIRED, Some(payload)),
                Err(e) => tracing::warn!("序列化定时器事件失败: {e}"),
            }
        })
    }
}

#[async_trait::async_trait]
impl HostCallHandler for PluginHostCallHandler {
    async fn handle_host_call(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
    ) -> Result<Option<Box<RawValue>>, JsonRpcError> {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                "收到插件 host/* 调用: plugin={} method={} params={}",
                self.plugin_id,
                method,
                summarize_raw(params.as_deref())
            );
        }

        let params_ref = params.as_deref();
        let handle = self
            .host_api
            .get_plugin_handle(&self.plugin_id)
            .ok_or_else(|| JsonRpcError::new(codes::PLUGIN_ERROR, "PluginHandle not found"))?;

        match method {
            host::LOG => {
                let p: LogParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let Some(suppressed) = self.log_limiter.lock().acquire(Instant::now()) else {
                    return Ok(None);
                };
                if suppressed > 0 {
                    tracing::warn!(
                        "[plugin {}] 已抑制 {} 条超频日志",
                        self.plugin_id,
                        suppressed
                    );
                }
                let message = truncate_plugin_log_message(&p.message, MAX_PLUGIN_LOG_MESSAGE_BYTES);
                match p.level.as_str() {
                    "error" => tracing::error!("[plugin {}] {}", self.plugin_id, message),
                    "warn" => tracing::warn!("[plugin {}] {}", self.plugin_id, message),
                    "debug" => tracing::debug!("[plugin {}] {}", self.plugin_id, message),
                    _ => tracing::info!("[plugin {}] {}", self.plugin_id, message),
                }
                Ok(None)
            }
            host::NOTIFY => {
                let p: NotifyParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                if !self.notify_bucket.lock().try_acquire(Instant::now()) {
                    return Err(JsonRpcError::new(
                        codes::QUOTA_EXCEEDED,
                        "桌面通知频率超限（突发上限 3 条，持续上限 1 条 / 5 秒）",
                    ));
                }
                if let Some(host) = self.host.clone() {
                    let attributed_title =
                        format_attributed_notify_title(&self.plugin_name, &p.title);
                    let message = p.message;
                    run_blocking(move || host.notify(&attributed_title, &message)).await?;
                }
                Ok(None)
            }
            host::SHELL_OPEN => {
                self.require_permission(PluginPermission::Shell, method)?;
                let p: ShellOpenParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .shell_open(p.target)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            host::SHELL_OPEN_FOLDER => {
                self.require_permission(PluginPermission::Shell, method)?;
                let p: ShellOpenFolderParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .shell_open_folder(&p.path)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            host::SHELL_EXECUTE_ELEVATION => {
                self.require_permission(PluginPermission::Elevation, method)?;
                let p: ShellExecuteElevationParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .shell_execute_elevation(&p.path)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            host::SHELL_EXECUTE_COMMAND => {
                self.require_permission(PluginPermission::Shell, method)?;
                let p: ShellExecuteCommandParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .shell_execute_command(&p.cmd, p.mode)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            // 按进程名激活（方法名与语义一致：processName）。
            host::WINDOW_ACTIVATE_BY_PROCESS => {
                self.require_permission(PluginPermission::Window, method)?;
                let p: WindowActivateByProcessParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let activated = handle
                    .activate_window_by_process(&p.process_name)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&activated)
            }
            // 按 PID 激活。
            host::WINDOW_ACTIVATE_BY_PID => {
                self.require_permission(PluginPermission::Window, method)?;
                let p: WindowActivateParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let activated = handle
                    .activate_window_by_pid(p.pid)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&activated)
            }
            // 按窗口标题片段激活。
            host::WINDOW_ACTIVATE_BY_TITLE => {
                self.require_permission(PluginPermission::Window, method)?;
                let p: WindowActivateByTitleParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let activated = handle
                    .activate_window_by_title(&p.title)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&activated)
            }
            // 提取失败回退默认图标（与 icon.extract 的严格语义不同）。
            host::ICON_GET => {
                let p: IconRequestParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let bytes = handle.get_icon_or_default(p.request).await;
                to_rpc_raw(&STANDARD.encode(&bytes))
            }
            // 严格提取：失败返回错误，不回退默认图标。
            host::ICON_EXTRACT => {
                let p: IconRequestParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let bytes = handle
                    .get_icon(p.request)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&STANDARD.encode(&bytes))
            }
            // 强制从磁盘提取并写回缓存。
            host::ICON_REFRESH => {
                let p: IconRequestParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let bytes = handle
                    .get_icon_and_update_cache(p.request)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&STANDARD.encode(&bytes))
            }
            host::APP_ENUMERATE => {
                self.require_permission(PluginPermission::Apps, method)?;
                let apps = handle.enumerate_apps().await;
                to_rpc_raw(&apps)
            }
            // 启动应用（返回进程 PID）。
            host::APP_LAUNCH => {
                self.require_permission(PluginPermission::Apps, method)?;
                let p: AppLaunchParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let pid = handle
                    .launch_app(&p.app_id, p.args.as_deref())
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&pid)
            }
            // 内置应用图标资源路径；未注册返回 null。
            host::APP_ICON_PATH => {
                let p: AppIconPathParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                to_rpc_raw(&handle.get_app_icon_path(&p.name))
            }
            host::PATH_RESOLVE => {
                let p: PathResolveParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                if !is_app_known_path(p.kind) {
                    self.require_permission(PluginPermission::PathExternal, method)?;
                }
                let handle = handle.clone();
                let kind = p.kind;
                let path = run_blocking(move || handle.resolve_path(kind))
                    .await?
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&path)
            }
            // 解析 .lnk 目标；失败返回 null。
            host::PATH_RESOLVE_LNK => {
                self.require_permission(PluginPermission::PathExternal, method)?;
                let p: PathResolveLnkParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let handle = handle.clone();
                let lnk_path = p.lnk_path;
                let target = run_blocking(move || handle.resolve_lnk_target(&lnk_path)).await?;
                to_rpc_raw(&target)
            }
            // 目录 desktop.ini 的本地化文件名表。
            host::PATH_LOCALIZED_NAMES => {
                self.require_permission(PluginPermission::PathExternal, method)?;
                let p: PathLocalizedNamesParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let handle = handle.clone();
                let dir_path = p.dir_path;
                let names = run_blocking(move || {
                    handle.parse_localized_names_from_dir(Path::new(&dir_path))
                })
                .await?;
                to_rpc_raw(&names)
            }
            // 写系统剪贴板。
            host::CLIPBOARD_SET_TEXT => {
                self.require_permission(PluginPermission::Clipboard, method)?;
                let p: ClipboardSetTextParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let handle = handle.clone();
                let text = p.text;
                run_blocking(move || handle.set_clipboard_text(&text))
                    .await?
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            // 平台能力集（camelCase 名称数组），插件据此降级。
            host::PLATFORM_CAPABILITIES => to_rpc_raw(&handle.capabilities().to_list()),
            // 更新本插件的 SDK 配置（如图标缓存等级）。
            host::SDK_CONFIG_UPDATE => {
                let p: SdkConfigUpdateParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle.update_config(p.config);
                Ok(None)
            }
            host::RESOURCE_UPLOAD => {
                self.require_permission(PluginPermission::PathExternal, method)?;
                let p: ResourceUploadParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let result = handle
                    .resource_upload(&p.resource_id, &p.file_path, p.max_size)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&result)
            }
            host::RESOURCE_PUT => {
                let p: ResourcePutParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let bytes = STANDARD
                    .decode(&p.bytes_b64)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .resource_put(&p.resource_id, &bytes)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            host::RESOURCE_GET => {
                let p: ResourceGetParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let data = handle
                    .resource_get(&p.resource_id)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&STANDARD.encode(&data))
            }
            host::RESOURCE_DELETE => {
                let p: ResourceDeleteParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .resource_delete(&p.resource_id)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            host::RESOURCE_LIST => {
                let _p: ResourceListParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let keys = handle
                    .resource_list()
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&keys)
            }
            // 插件本地缓存：不经 StorageService，仅落在本地缓存目录。
            host::CACHE_PUT => {
                let p: CachePutParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let bytes = STANDARD
                    .decode(&p.bytes_b64)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .cache_put(&p.domain, &p.key, &bytes)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            // 缓存未命中返回 null（区别于空字节数据）。
            host::CACHE_GET => {
                let p: CacheGetParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let data = handle
                    .cache_get(&p.domain, &p.key)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                match data {
                    Some(bytes) => to_rpc_raw(&STANDARD.encode(&bytes)),
                    None => Ok(None),
                }
            }
            host::CACHE_DELETE => {
                let p: CacheDeleteParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .cache_delete(&p.domain, &p.key)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            host::CACHE_CLEANUP => {
                let p: CacheCleanupParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle
                    .cache_cleanup(&p.domain, p.max_entries)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            // 定时器：宿主保管回调，到期经推送通道发 plugin/timer.fired。
            host::TIMER_SET_TIMEOUT => {
                let p: TimerSetTimeoutParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let (sink, reg_gen, reg_cancel_gen, guard) = self.reserve_timer_slot()?;
                let id = handle
                    .set_timeout(
                        Duration::from_millis(p.delay_ms),
                        Self::timer_callback(sink, Arc::downgrade(&self.sink_state), true),
                    )
                    .await
                    .map_err(host_api_error_to_rpc)?;
                if !guard.finish(reg_gen, reg_cancel_gen, Some(id)) {
                    let _ = handle.cancel_timer(id).await;
                    return Err(JsonRpcError::new(
                        codes::PLUGIN_ERROR,
                        "事件推送通道在定时器注册期间已关闭或触发了全部取消",
                    ));
                }
                to_rpc_raw(&id.value())
            }
            host::TIMER_SET_INTERVAL => {
                let p: TimerSetIntervalParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let interval = Duration::from_millis(p.interval_ms);
                if interval < MIN_TIMER_INTERVAL {
                    return Err(JsonRpcError::new(
                        codes::INVALID_PARAMS,
                        format!(
                            "intervalMs ({}) 低于最小允许间隔 {}ms",
                            p.interval_ms,
                            MIN_TIMER_INTERVAL.as_millis()
                        ),
                    ));
                }
                let (sink, reg_gen, reg_cancel_gen, guard) = self.reserve_timer_slot()?;
                let id = handle
                    .set_interval(
                        interval,
                        Self::timer_callback(sink, Arc::downgrade(&self.sink_state), false),
                    )
                    .await
                    .map_err(host_api_error_to_rpc)?;
                if !guard.finish(reg_gen, reg_cancel_gen, Some(id)) {
                    let _ = handle.cancel_timer(id).await;
                    return Err(JsonRpcError::new(
                        codes::PLUGIN_ERROR,
                        "事件推送通道在定时器注册期间已关闭或触发了全部取消",
                    ));
                }
                to_rpc_raw(&id.value())
            }
            host::TIMER_CANCEL => {
                let p: TimerCancelParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let id = TimerId::new(p.id);
                handle
                    .cancel_timer(id)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                self.sink_state.lock().timers.active.remove(&id);
                Ok(None)
            }
            host::TIMER_CANCEL_ALL => {
                let _p: TimerCancelAllParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let _cancel_guard = self.begin_cancel_all();
                handle
                    .cancel_all_timers()
                    .await
                    .map_err(host_api_error_to_rpc)?;
                Ok(None)
            }
            // 订阅：宿主保存回调，事件到达时经推送通道转发；（取消）订阅按插件内 ID 前缀隔离。
            host::HOTKEY_SUBSCRIBE => {
                self.require_permission(PluginPermission::Events, method)?;
                let p: HotkeySubscribeParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let (sink, guard) = self.reserve_subscription(SubscriptionFamily::Hotkey, &p.id)?;
                let sub_id = p.id.clone();
                let callback: HotkeyCallback = Arc::new(move |ev: HotkeyEvent| {
                    match to_raw(&HotkeyEventParams {
                        id: sub_id.clone(),
                        event: ev,
                    }) {
                        Ok(payload) => sink.notify(event::HOTKEY_EVENT, Some(payload)),
                        Err(e) => tracing::warn!("序列化按键事件失败: {e}"),
                    }
                });
                handle.register_hotkey_callback(&p.id, p.filter, callback);
                match guard.finish(p.id.clone()) {
                    SubscriptionCommitResult::Committed => Ok(None),
                    SubscriptionCommitResult::StaleNeedUnregister => {
                        handle.unregister_hotkey_callback(&p.id);
                        Err(JsonRpcError::new(
                            codes::PLUGIN_ERROR,
                            "事件推送通道在订阅注册期间已关闭",
                        ))
                    }
                    SubscriptionCommitResult::StaleSupersededByNewer => Err(JsonRpcError::new(
                        codes::PLUGIN_ERROR,
                        "事件推送通道在订阅注册期间已关闭",
                    )),
                }
            }
            host::HOTKEY_UNSUBSCRIBE => {
                let p: HotkeyUnsubscribeParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle.unregister_hotkey_callback(&p.id);
                self.remove_subscription(SubscriptionFamily::Hotkey, &p.id);
                Ok(None)
            }
            host::INSTALLATION_SUBSCRIBE => {
                self.require_permission(PluginPermission::Events, method)?;
                let p: InstallationSubscribeParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let (sink, guard) =
                    self.reserve_subscription(SubscriptionFamily::Installation, &p.id)?;
                let sub_id = p.id.clone();
                let callback: InstallationCallback = Arc::new(move |ev: InstallationEvent| {
                    match to_raw(&InstallationEventParams {
                        id: sub_id.clone(),
                        event: ev,
                    }) {
                        Ok(payload) => sink.notify(event::INSTALLATION_EVENT, Some(payload)),
                        Err(e) => tracing::warn!("序列化安装事件失败: {e}"),
                    }
                });
                handle.register_installation_callback(&p.id, callback);
                match guard.finish(p.id.clone()) {
                    SubscriptionCommitResult::Committed => Ok(None),
                    SubscriptionCommitResult::StaleNeedUnregister => {
                        handle.unregister_installation_callback(&p.id);
                        Err(JsonRpcError::new(
                            codes::PLUGIN_ERROR,
                            "事件推送通道在订阅注册期间已关闭",
                        ))
                    }
                    SubscriptionCommitResult::StaleSupersededByNewer => Err(JsonRpcError::new(
                        codes::PLUGIN_ERROR,
                        "事件推送通道在订阅注册期间已关闭",
                    )),
                }
            }
            host::INSTALLATION_UNSUBSCRIBE => {
                let p: InstallationUnsubscribeParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle.unregister_installation_callback(&p.id);
                self.remove_subscription(SubscriptionFamily::Installation, &p.id);
                Ok(None)
            }
            host::FOCUS_SUBSCRIBE => {
                self.require_permission(PluginPermission::Events, method)?;
                let p: FocusSubscribeParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let (sink, guard) = self.reserve_subscription(SubscriptionFamily::Focus, &p.id)?;
                let sub_id = p.id.clone();
                let callback: FocusCallback = Arc::new(move |ev: FocusEvent| {
                    match to_raw(&FocusEventParams {
                        id: sub_id.clone(),
                        event: ev,
                    }) {
                        Ok(payload) => sink.notify(event::FOCUS_EVENT, Some(payload)),
                        Err(e) => tracing::warn!("序列化焦点事件失败: {e}"),
                    }
                });
                handle.register_focus_callback(&p.id, callback);
                match guard.finish(p.id.clone()) {
                    SubscriptionCommitResult::Committed => Ok(None),
                    SubscriptionCommitResult::StaleNeedUnregister => {
                        handle.unregister_focus_callback(&p.id);
                        Err(JsonRpcError::new(
                            codes::PLUGIN_ERROR,
                            "事件推送通道在订阅注册期间已关闭",
                        ))
                    }
                    SubscriptionCommitResult::StaleSupersededByNewer => Err(JsonRpcError::new(
                        codes::PLUGIN_ERROR,
                        "事件推送通道在订阅注册期间已关闭",
                    )),
                }
            }
            host::FOCUS_UNSUBSCRIBE => {
                let p: FocusUnsubscribeParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                handle.unregister_focus_callback(&p.id);
                self.remove_subscription(SubscriptionFamily::Focus, &p.id);
                Ok(None)
            }
            // 查询宿主当前界面语言（如 "zh-Hans"），插件按需本地化动态文本。
            host::GET_LOCALE => to_rpc_raw(&self.i18n.current_language()),
            // 查询宿主当前实际生效主题，system 模式由 PluginHandle 解析。
            host::GET_THEME => {
                let handle = handle.clone();
                let theme = run_blocking(move || handle.get_theme())
                    .await?
                    .map_err(host_api_error_to_rpc)?;
                let label = match theme {
                    Theme::Light => "light",
                    Theme::Dark => "dark",
                };
                to_rpc_raw(&label)
            }
            // 查询系统主题（未应用宿主显式 light/dark 配置）。
            host::THEME_GET_SYSTEM => {
                let handle = handle.clone();
                let theme = run_blocking(move || handle.get_system_theme())
                    .await?
                    .map_err(host_api_error_to_rpc)?;
                let label = match theme {
                    Theme::Light => "light",
                    Theme::Dark => "dark",
                };
                to_rpc_raw(&label)
            }
            // 参数模板：完整解析（受 clipboard 权限保护）/ 统计用户参数数量 / 判断是否含系统参数。
            host::PARAMETER_RESOLVE => {
                self.require_permission(PluginPermission::Clipboard, method)?;
                let p: ParameterResolveParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let snapshot = match p.snapshot {
                    Some(snap) => snap,
                    None => self
                        .snapshot_provider
                        .as_ref()
                        .map(|provider| provider())
                        .unwrap_or_else(ParameterSnapshot::empty),
                };
                let result = handle
                    .resolve_parameters(&p.template, &p.user_args, &snapshot)
                    .await
                    .map_err(host_api_error_to_rpc)?;
                to_rpc_raw(&result)
            }
            host::PARAMETER_COUNT_USER => {
                let p: ParameterTemplateParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                to_rpc_raw(&handle.count_user_parameters(&p.template))
            }
            host::PARAMETER_HAS_SYSTEM => {
                let p: ParameterTemplateParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                to_rpc_raw(&handle.has_system_parameters(&p.template))
            }
            // 全网模型清单（聚合缓存）。
            host::MODEL_LIST => {
                self.require_permission(PluginPermission::Model, method)?;
                to_rpc_raw(&handle.model_list())
            }
            // 按 model_id 查询单个已启用模型详情；未启用或不存在返回 null。
            host::MODEL_INFO => {
                self.require_permission(PluginPermission::Model, method)?;
                let p: ModelInfoParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                to_rpc_raw(&handle.model_info(&p.model_id))
            }
            // 按 model_id 调用文本生成。
            host::MODEL_CHAT => {
                self.require_permission(PluginPermission::Model, method)?;
                let req: ModelChatRequest = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let _permit = self.acquire_model_permit()?;
                let resp = handle.model_chat(req).await.map_err(model_error_to_rpc)?;
                to_rpc_raw(&resp)
            }
            // 按 model_id 启动跨进程流式对话，经可靠事件通道顺序推送 `plugin/model.stream_chunk`。
            host::MODEL_STREAM_CHAT => {
                self.require_permission(PluginPermission::Model, method)?;
                let p: ModelStreamChatParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                if p.stream_id.trim().is_empty() {
                    return Err(JsonRpcError::new(
                        codes::INVALID_PARAMS,
                        "streamId 不能为空",
                    ));
                }
                match handle.model_info(&p.request.model_id) {
                    None => {
                        return Err(model_error_to_rpc(ModelError::ModelNotFound(
                            p.request.model_id,
                        )));
                    }
                    Some(info) => match info.kind {
                        ModelKind::Chat {
                            supports_stream: true,
                            ..
                        } => {}
                        _ => {
                            return Err(model_error_to_rpc(ModelError::NotSupported));
                        }
                    },
                }

                let permit = self.acquire_model_permit()?;
                let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
                let (sink, token) = {
                    let mut state = self.sink_state.lock();
                    let sink = state.event_sink.clone().ok_or_else(|| {
                        JsonRpcError::new(
                            codes::PLUGIN_ERROR,
                            "事件推送通道未就绪（插件进程未运行）",
                        )
                    })?;
                    if state.active_model_streams.contains_key(&p.stream_id) {
                        return Err(JsonRpcError::new(
                            codes::INVALID_PARAMS,
                            format!("重复的 streamId: {}", p.stream_id),
                        ));
                    }
                    state.next_stream_token = state.next_stream_token.wrapping_add(1);
                    let token = state.next_stream_token;
                    state
                        .active_model_streams
                        .insert(p.stream_id.clone(), (token, cancel_tx));
                    (sink, token)
                };

                let stream_id = p.stream_id;
                let req = p.request;
                let sink_state = Arc::clone(&self.sink_state);
                let plugin_id = self.plugin_id.clone();

                crate::runtime::spawn(async move {
                    let _permit = permit;
                    let _cleanup_guard = ModelStreamCleanupGuard {
                        sink_state,
                        stream_id: stream_id.clone(),
                        token,
                    };
                    let (chunk_tx, mut chunk_rx) =
                        tokio::sync::mpsc::channel::<ModelStreamChunk>(32);
                    let mut stream_fut = Some(Box::pin(async move {
                        handle.model_stream_chat(req, chunk_tx).await
                    }));
                    let mut stream_res: Option<Result<(), ModelError>> = None;
                    let mut rx_closed = false;
                    let mut terminal_sent = false;

                    loop {
                        tokio::select! {
                            biased;
                            _ = wait_stream_cancel(&mut cancel_rx) => {
                                drop(stream_fut);
                                return;
                            }
                            maybe_chunk = chunk_rx.recv(), if !rx_closed => {
                                match maybe_chunk {
                                    Some(chunk) => {
                                        if matches!(
                                            chunk,
                                            ModelStreamChunk::Done { .. } | ModelStreamChunk::Error(_)
                                        ) {
                                            terminal_sent = true;
                                        }
                                        let raw = match to_raw(&ModelStreamChunkEvent {
                                            stream_id: stream_id.clone(),
                                            chunk,
                                        }) {
                                            Ok(raw) => raw,
                                            Err(err) => {
                                                tracing::warn!(
                                                    plugin_id = %plugin_id,
                                                    stream_id = %stream_id,
                                                    error = %err,
                                                    "序列化模型流式分片失败，中止流"
                                                );
                                                drop(stream_fut);
                                                return;
                                            }
                                        };
                                        let send_res = tokio::select! {
                                            biased;
                                            _ = wait_stream_cancel(&mut cancel_rx) => {
                                                drop(stream_fut);
                                                return;
                                            }
                                            res = sink.notify_reliable(event::MODEL_STREAM_CHUNK, Some(raw)) => res,
                                        };
                                        if let Err(err) = send_res {
                                            tracing::warn!(
                                                plugin_id = %plugin_id,
                                                stream_id = %stream_id,
                                                error = %err,
                                                "可靠推送模型流式分片失败，立即中止上游流并释放并发许可"
                                            );
                                            drop(stream_fut);
                                            return;
                                        }
                                    }
                                    None => {
                                        rx_closed = true;
                                    }
                                }
                            }
                            res = async {
                                stream_fut
                                    .as_mut()
                                    .expect("stream_fut 存在时才会进入分支")
                                    .await
                            }, if stream_fut.is_some() => {
                                stream_fut = None;
                                stream_res = Some(res);
                            }
                        }
                        if rx_closed && stream_fut.is_none() {
                            break;
                        }
                    }

                    if !terminal_sent {
                        let fallback_chunk = match stream_res {
                            Some(Err(err)) => ModelStreamChunk::Error(err.to_string()),
                            _ => ModelStreamChunk::Done {
                                finish_reason: None,
                            },
                        };
                        if let Ok(raw) = to_raw(&ModelStreamChunkEvent {
                            stream_id,
                            chunk: fallback_chunk,
                        }) {
                            let _ = tokio::select! {
                                biased;
                                _ = wait_stream_cancel(&mut cancel_rx) => Ok(()),
                                res = sink.notify_reliable(event::MODEL_STREAM_CHUNK, Some(raw)) => res,
                            };
                        }
                    }
                });

                Ok(None)
            }
            // 取消本插件发起的在途模型流（基础清理能力，无需额外高危权限）。
            host::MODEL_STREAM_CANCEL => {
                let p: ModelStreamCancelParams = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let cancel_tx = self
                    .sink_state
                    .lock()
                    .active_model_streams
                    .remove(&p.stream_id)
                    .map(|(_, tx)| tx);
                if let Some(tx) = cancel_tx {
                    let _ = tx.send(true);
                }
                Ok(None)
            }
            // 按 model_id 调用文本向量化。
            host::MODEL_EMBEDDING => {
                self.require_permission(PluginPermission::Model, method)?;
                let req: ModelEmbeddingRequest = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let _permit = self.acquire_model_permit()?;
                let resp = handle
                    .model_embedding(req)
                    .await
                    .map_err(model_error_to_rpc)?;
                to_rpc_raw(&resp)
            }
            // 按 model_id 计算查询向量与多个目标向量的相似度。
            host::MODEL_SIMILARITY => {
                self.require_permission(PluginPermission::Model, method)?;
                let req: ModelSimilarityRequest = parse_raw(params_ref)
                    .map_err(|e| JsonRpcError::new(codes::INVALID_PARAMS, e.to_string()))?;
                let _permit = self.acquire_model_permit()?;
                let resp = handle
                    .model_similarity(req)
                    .await
                    .map_err(model_error_to_rpc)?;
                to_rpc_raw(&resp)
            }
            _ => Err(JsonRpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("host method not found: {}", method),
            )),
        }
    }

    /// 记录插件进程的推送通道并递增代际号（spawn 后由 plugin-host 注入；重启时覆盖为新通道）。
    fn attach_event_sink(&self, sink: Arc<dyn PluginEventSink>) {
        let mut state = self.sink_state.lock();
        state.event_sink = Some(sink);
        state.generation = state.generation.wrapping_add(1);
    }

    /// 推送通道失效（进程卸载/崩溃）：清空通道、递增代际号、中止全部活跃模型流、
    /// 注销该插件的订阅回调（保留在途 `pending_*` 计数交由各自 RAII 守卫结算），
    /// 并有界（1s）等待取消其全部定时器完成（在 `HostApi::unregister` 之前调用）。
    async fn detach_event_sink(&self) {
        let (hotkey_subs, installation_subs, focus_subs, streams) = {
            let mut state = self.sink_state.lock();
            state.event_sink = None;
            state.generation = state.generation.wrapping_add(1);
            state.timers.active.clear();
            state.timers.early_fired.clear();
            (
                std::mem::take(&mut state.subscriptions.hotkey),
                std::mem::take(&mut state.subscriptions.installation),
                std::mem::take(&mut state.subscriptions.focus),
                std::mem::take(&mut state.active_model_streams),
            )
        };
        for (_, (_, cancel_tx)) in streams {
            let _ = cancel_tx.send(true);
        }
        let Some(handle) = self.host_api.get_plugin_handle(&self.plugin_id) else {
            return;
        };
        for id in hotkey_subs {
            handle.unregister_hotkey_callback(&id);
        }
        for id in installation_subs {
            handle.unregister_installation_callback(&id);
        }
        for id in focus_subs {
            handle.unregister_focus_callback(&id);
        }
        // 有界等待取消该插件的全部定时器，避免与重启新实例或卸载清理产生竞态。
        match tokio::time::timeout(Duration::from_secs(1), handle.cancel_all_timers()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("卸载时取消插件定时器失败: {e}"),
            Err(_) => tracing::warn!("卸载时取消插件定时器超时（>1s），已继续清理"),
        }
    }

    /// 在持有插件操作锁准备启动子进程前注册 `HostApi` 句柄，防止在锁外注册与 `on_crash` 竞态。
    fn prepare_host_handle(&self) {
        self.host_api.register(
            &self.plugin_id,
            hare_plugin_api::host::PluginSdkConfig::default(),
        );
    }

    /// 在加载/重启失败或卸载收尾后注销 `HostApi` 句柄，避免残留句柄导致 `HostApi` 引用环泄漏。
    fn release_host_handle(&self) {
        self.host_api.unregister(&self.plugin_id);
    }

    /// 崩溃重启失败并完成进程回滚与错误记录后向宿主广播 `(Error, false)` 状态，
    /// 确保界面刷新插件列表时 `plugins` 已摘除且 `last_error` 已就绪。
    fn on_restart_failed(&self, _reason: &str) {
        if let Some(host) = &self.host {
            host.emit_plugin_state_changed(&self.plugin_id, PluginRuntimeState::Error, false);
        }
    }
}

/// 在进程级 runtime 的阻塞线程池上执行同步操作，并将异常终止映射为 `INTERNAL_ERROR`。
async fn run_blocking<F, R>(f: F) -> Result<R, JsonRpcError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    crate::runtime::spawn_blocking(f)
        .await
        .map_err(|e| JsonRpcError::new(codes::INTERNAL_ERROR, format!("阻塞宿主调用异常终止: {e}")))
}

/// 将返回值序列化为原始 JSON 响应，序列化失败返回 `INTERNAL_ERROR`（绝不吞错返回 null）。
fn to_rpc_raw<T: serde::Serialize + ?Sized>(
    value: &T,
) -> Result<Option<Box<RawValue>>, JsonRpcError> {
    to_raw(value)
        .map(Some)
        .map_err(|e| JsonRpcError::new(codes::INTERNAL_ERROR, e.to_string()))
}

/// 将 `HostApiError` 映射为 JSON-RPC 错误（配额超限映射 `QUOTA_EXCEEDED`，其余映射 `PLUGIN_ERROR`）。
fn host_api_error_to_rpc(e: HostApiError) -> JsonRpcError {
    match e {
        HostApiError::QuotaExceeded { .. } => {
            JsonRpcError::new(codes::QUOTA_EXCEEDED, e.to_string())
        }
        other => JsonRpcError::new(codes::PLUGIN_ERROR, other.to_string()),
    }
}

/// 判断 `KnownPath` 是否属于默认开放给插件的 `App*` 应用专用目录（不携带 `PathExternal` 权限）。
fn is_app_known_path(kind: KnownPath) -> bool {
    match kind {
        KnownPath::AppDataDir
        | KnownPath::AppLogDir
        | KnownPath::AppIconCacheDir
        | KnownPath::AppConfigDir
        | KnownPath::AppCacheDir => true,
        KnownPath::CommonStartMenu
        | KnownPath::UserStartMenu
        | KnownPath::UserDesktop
        | KnownPath::CommonDesktop
        | KnownPath::UserAppDataRoaming
        | KnownPath::UserAppDataLocal
        | KnownPath::UserDocuments
        | KnownPath::UserDownloads
        | KnownPath::UserHome => false,
    }
}

/// 为桌面通知标题自动注入不可伪造的插件名来源前缀。
fn format_attributed_notify_title(plugin_name: &str, title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        format!("[{plugin_name}]")
    } else {
        format!("[{plugin_name}] {trimmed}")
    }
}

/// 将模型服务错误映射为 JSON-RPC 错误（专用错误码 + 原始消息）。
/// 插件经 host/model.* 调用可区分 ModelNotFound / ProviderUnavailable 等语义。
fn model_error_to_rpc(e: hare_plugin_api::services::model::ModelError) -> JsonRpcError {
    use hare_plugin_api::services::model::ModelError;
    let (code, message) = match e {
        ModelError::NotSupported => (codes::MODEL_NOT_SUPPORTED, e.to_string()),
        ModelError::ModelNotFound(_) => (codes::MODEL_NOT_FOUND, e.to_string()),
        ModelError::ProviderUnavailable(_) => (codes::MODEL_PROVIDER_UNAVAILABLE, e.to_string()),
        ModelError::InvalidRequest(_) => (codes::MODEL_INVALID_REQUEST, e.to_string()),
        ModelError::Transport(_) => (codes::MODEL_TRANSPORT, e.to_string()),
        ModelError::Internal(_) => (codes::INTERNAL_ERROR, e.to_string()),
    };
    JsonRpcError::new(code, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::HostApiError;
    use hare_plugin_api::host::PluginSdkConfig;
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::theme::{Theme, ThemeProvider};
    use hare_plugin_api::services::timer::TokioTimerManager;
    use serde_json::{Value, json};

    struct TestThemeProvider;

    impl ThemeProvider for TestThemeProvider {
        fn current_system_theme(&self) -> Result<Theme, HostApiError> {
            Ok(Theme::Light)
        }
    }

    struct NoopSink;

    #[async_trait::async_trait]
    impl PluginEventSink for NoopSink {
        fn notify(&self, _method: &str, _params: Option<Box<RawValue>>) {}

        async fn notify_reliable(
            &self,
            _method: &str,
            _params: Option<Box<RawValue>>,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    async fn call_host_json(
        handler: &PluginHostCallHandler,
        method: &str,
        params: Value,
    ) -> Result<Value, JsonRpcError> {
        let raw = if params.is_null() {
            None
        } else {
            Some(to_raw(&params).expect("test serialize params"))
        };
        let res = handler.handle_host_call(method, raw).await?;
        Ok(parse_raw(res.as_deref()).expect("test parse result"))
    }

    fn test_handler() -> (Arc<HostApi>, PluginHostCallHandler) {
        test_handler_with(HashSet::new(), None, None, None)
    }

    #[tokio::test]
    async fn timer_set_interval_rejects_zero_and_sub_100ms_with_invalid_params() {
        let (api, handler) = test_handler();

        // 验证在未绑定事件通道时也会在入口第一时间校验并返回 INVALID_PARAMS
        for ms in [0u64, 50u64] {
            let err = call_host_json(
                &handler,
                host::TIMER_SET_INTERVAL,
                json!({ "intervalMs": ms }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                codes::INVALID_PARAMS,
                "未绑定通道时 intervalMs={ms} 也应返回 INVALID_PARAMS，实际为 {err:?}"
            );
        }

        handler.attach_event_sink(Arc::new(NoopSink));

        for ms in [0u64, 50u64] {
            let err = call_host_json(
                &handler,
                host::TIMER_SET_INTERVAL,
                json!({ "intervalMs": ms }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                codes::INVALID_PARAMS,
                "intervalMs={ms} 应返回 INVALID_PARAMS，实际为 {err:?}"
            );
        }

        let ok = call_host_json(
            &handler,
            host::TIMER_SET_INTERVAL,
            json!({ "intervalMs": 100 }),
        )
        .await;
        assert!(ok.is_ok(), "intervalMs=100 应当成功: {ok:?}");

        if let Some(handle) = api.get_plugin_handle("com.test.timer") {
            let _ = handle.cancel_all_timers().await;
        }
        api.unregister("com.test.timer");
    }

    #[tokio::test]
    async fn timer_registration_racing_with_detach_event_sink_rolls_back_without_leak() {
        use hare_plugin_api::services::timer::{TimerId, TimerManager, TimerMode};
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::sync::Notify;

        struct BlockingTimerManager {
            next_id: AtomicU64,
            entered: Arc<Notify>,
            proceed: Arc<Notify>,
            active: Arc<parking_lot::Mutex<HashSet<TimerId>>>,
        }

        #[async_trait::async_trait]
        impl TimerManager for BlockingTimerManager {
            fn allocate_id(&self) -> TimerId {
                TimerId::new(self.next_id.fetch_add(1, Ordering::SeqCst))
            }

            async fn set_timer_with_id(
                &self,
                id: TimerId,
                _delay: Duration,
                _mode: TimerMode,
                _callback: TimerCallback,
            ) -> Result<(), HostApiError> {
                self.active.lock().insert(id);
                self.entered.notify_one();
                self.proceed.notified().await;
                Ok(())
            }

            async fn cancel_timer(&self, id: TimerId) -> Result<(), HostApiError> {
                self.active.lock().remove(&id);
                Ok(())
            }

            async fn cancel_all(&self) -> Result<(), HostApiError> {
                self.active.lock().clear();
                Ok(())
            }
        }

        let entered = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let active = Arc::new(parking_lot::Mutex::new(HashSet::new()));
        let timer_mgr = Arc::new(BlockingTimerManager {
            next_id: AtomicU64::new(1),
            entered: entered.clone(),
            proceed: proceed.clone(),
            active: active.clone(),
        });

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        let api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(timer_mgr)
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("构建测试 HostApi 失败"),
        );
        let plugin_id = "com.test.toctou".to_string();
        api.register(&plugin_id, PluginSdkConfig::default());
        let i18n = I18nManager::load(std::path::PathBuf::from("nonexistent-locales"));
        let handler = Arc::new(PluginHostCallHandler::new(
            api.clone(),
            plugin_id,
            "Test TOCTOU".to_string(),
            None,
            i18n,
            HashSet::new(),
            None,
        ));
        handler.attach_event_sink(Arc::new(NoopSink));

        let entered_wait = entered.notified();
        let (reg_res, _) = tokio::join!(
            call_host_json(&handler, host::TIMER_SET_TIMEOUT, json!({ "delayMs": 500 })),
            async {
                tokio::time::timeout(Duration::from_secs(2), entered_wait)
                    .await
                    .expect("timer registration should enter TimerManager");
                // 在定时器注册 .await 期间执行 detach_event_sink
                handler.detach_event_sink().await;
                proceed.notify_one();
            }
        );

        assert!(
            reg_res.is_err(),
            "与 detach 竞态的定时器注册必须被拒绝并回滚，实际: {reg_res:?}"
        );
        assert_eq!(active.lock().len(), 0, "回滚后不得残留活跃定时器");
        api.unregister("com.test.toctou");
    }

    #[tokio::test]
    async fn hotkey_subscribe_after_detach_event_sink_fails_without_recording_subscription() {
        use hare_plugin_api::services::hotkey::types::HotkeyEventFilter;
        use hare_plugin_protocol::PluginPermission;
        use std::collections::HashSet;

        let (api, handler) =
            test_handler_with(HashSet::from([PluginPermission::Events]), None, None, None);
        handler.attach_event_sink(Arc::new(NoopSink));
        handler.detach_event_sink().await;

        let params = serde_json::to_value(HotkeySubscribeParams {
            id: "late-hk".to_string(),
            filter: HotkeyEventFilter::All,
        })
        .expect("serialize HotkeySubscribeParams");
        let err = call_host_json(&handler, host::HOTKEY_SUBSCRIBE, params)
            .await
            .expect_err("detach 后注册订阅必须被拒绝");
        assert_eq!(err.code, codes::PLUGIN_ERROR);
        assert!(
            handler.sink_state.lock().subscriptions.hotkey.is_empty(),
            "detach 后不得写入 subscriptions"
        );
        api.unregister("com.test.timer");
    }

    fn test_handler_with(
        granted_permissions: std::collections::HashSet<hare_plugin_protocol::PluginPermission>,
        snapshot_provider: Option<SnapshotProvider>,
        host: Option<Arc<dyn Host>>,
        model_service: Option<Arc<dyn hare_plugin_api::services::model::ModelService>>,
    ) -> (Arc<HostApi>, PluginHostCallHandler) {
        test_handler_with_paths(
            granted_permissions,
            snapshot_provider,
            host,
            model_service,
            None,
            None,
        )
    }

    fn test_handler_with_paths(
        granted_permissions: std::collections::HashSet<hare_plugin_protocol::PluginPermission>,
        snapshot_provider: Option<SnapshotProvider>,
        host: Option<Arc<dyn Host>>,
        model_service: Option<Arc<dyn hare_plugin_api::services::model::ModelService>>,
        storage_root: Option<std::path::PathBuf>,
        cache_root: Option<std::path::PathBuf>,
    ) -> (Arc<HostApi>, PluginHostCallHandler) {
        use hare_plugin_api::services::path::{KnownPath, PathResolver};
        use hare_plugin_api::services::storage::local_storage::LocalStorageService;
        use hare_plugin_api::services::storage::storage_service::StorageService;

        struct CustomPathResolver {
            cache_dir: std::path::PathBuf,
        }

        impl PathResolver for CustomPathResolver {
            fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
                match path {
                    KnownPath::AppCacheDir => Ok(self.cache_dir.to_string_lossy().to_string()),
                    _ => Ok(self.cache_dir.to_string_lossy().to_string()),
                }
            }
        }

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        if let Some(cache_dir) = cache_root {
            platform.path_resolver = Arc::new(CustomPathResolver { cache_dir });
        }
        let storage: Arc<dyn StorageService> = match storage_root {
            Some(dir) => Arc::new(LocalStorageService::new(dir)),
            None => Arc::new(StubStorageService),
        };
        let api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(
                    hare_plugin_api::services::parameter::DefaultParameterResolver::new(),
                ))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(storage)
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(model_service.unwrap_or_else(|| Arc::new(StubModelService)))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("构建测试 HostApi 失败"),
        );
        let plugin_id = "com.test.timer".to_string();
        api.register(&plugin_id, PluginSdkConfig::default());
        let i18n = I18nManager::load(std::path::PathBuf::from("nonexistent-locales"));
        let handler = PluginHostCallHandler::new(
            api.clone(),
            plugin_id,
            "Test Plugin".to_string(),
            host,
            i18n,
            granted_permissions,
            snapshot_provider,
        );
        (api, handler)
    }

    #[tokio::test]
    async fn ungranted_high_risk_host_calls_return_permission_denied() {
        use hare_plugin_api::host::OpenTarget;
        use hare_plugin_api::services::IconRequest;
        use hare_plugin_api::services::hotkey::types::HotkeyEventFilter;
        use hare_plugin_api::services::path::KnownPath;
        use hare_plugin_api::services::shell::CommandRunMode;
        use hare_plugin_protocol::PluginPermission;
        use std::collections::HashSet;

        let (api, handler) = test_handler_with(HashSet::new(), None, None, None);
        handler.attach_event_sink(Arc::new(NoopSink));

        let denied_calls: Vec<(&str, Value)> = vec![
            // Shell
            (
                host::SHELL_OPEN,
                serde_json::to_value(ShellOpenParams {
                    target: OpenTarget::Url("https://example.com".into()),
                })
                .unwrap(),
            ),
            (
                host::SHELL_OPEN_FOLDER,
                serde_json::to_value(ShellOpenFolderParams { path: "C:/".into() }).unwrap(),
            ),
            (
                host::SHELL_EXECUTE_COMMAND,
                serde_json::to_value(ShellExecuteCommandParams {
                    cmd: "echo hi".into(),
                    mode: CommandRunMode::Background,
                })
                .unwrap(),
            ),
            // Elevation
            (
                host::SHELL_EXECUTE_ELEVATION,
                serde_json::to_value(ShellExecuteElevationParams {
                    path: "cmd.exe".into(),
                })
                .unwrap(),
            ),
            // Model
            (host::MODEL_LIST, Value::Null),
            (
                host::MODEL_INFO,
                serde_json::to_value(ModelInfoParams {
                    model_id: "stub/chat".into(),
                })
                .unwrap(),
            ),
            (
                host::MODEL_CHAT,
                json!({
                    "modelId": "stub/chat",
                    "messages": [{ "role": "user", "content": "hi" }]
                }),
            ),
            (
                host::MODEL_STREAM_CHAT,
                json!({
                    "streamId": "s-denied",
                    "request": {
                        "modelId": "stub/chat",
                        "messages": [{ "role": "user", "content": "hi" }]
                    }
                }),
            ),
            (
                host::MODEL_EMBEDDING,
                json!({
                    "modelId": "stub/emb",
                    "input": "hi",
                    "taskType": "query"
                }),
            ),
            (
                host::MODEL_SIMILARITY,
                json!({
                    "modelId": "stub/sim",
                    "query": "a",
                    "targets": ["b"]
                }),
            ),
            // Clipboard
            (
                host::CLIPBOARD_SET_TEXT,
                serde_json::to_value(ClipboardSetTextParams { text: "hi".into() }).unwrap(),
            ),
            (
                host::PARAMETER_RESOLVE,
                serde_json::to_value(ParameterResolveParams {
                    template: "{clip}".into(),
                    user_args: vec![],
                    snapshot: None,
                })
                .unwrap(),
            ),
            // Window
            (
                host::WINDOW_ACTIVATE_BY_PROCESS,
                serde_json::to_value(WindowActivateByProcessParams {
                    process_name: "notepad.exe".into(),
                })
                .unwrap(),
            ),
            (
                host::WINDOW_ACTIVATE_BY_PID,
                serde_json::to_value(WindowActivateParams { pid: 1234 }).unwrap(),
            ),
            (
                host::WINDOW_ACTIVATE_BY_TITLE,
                serde_json::to_value(WindowActivateByTitleParams {
                    title: "Notepad".into(),
                })
                .unwrap(),
            ),
            // Apps
            (host::APP_ENUMERATE, Value::Null),
            (
                host::APP_LAUNCH,
                serde_json::to_value(AppLaunchParams {
                    app_id: "demo".into(),
                    args: None,
                })
                .unwrap(),
            ),
            // Events
            (
                host::HOTKEY_SUBSCRIBE,
                serde_json::to_value(HotkeySubscribeParams {
                    id: "hk-1".into(),
                    filter: HotkeyEventFilter::All,
                })
                .unwrap(),
            ),
            (
                host::FOCUS_SUBSCRIBE,
                serde_json::to_value(FocusSubscribeParams { id: "fc-1".into() }).unwrap(),
            ),
            (
                host::INSTALLATION_SUBSCRIBE,
                serde_json::to_value(InstallationSubscribeParams { id: "in-1".into() }).unwrap(),
            ),
            // PathExternal
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDesktop,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserAppDataLocal,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDocuments,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDownloads,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserHome,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::CommonStartMenu,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserStartMenu,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::CommonDesktop,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserAppDataRoaming,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserAppDataLocal,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDocuments,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDownloads,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserHome,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE_LNK,
                serde_json::to_value(PathResolveLnkParams {
                    lnk_path: "a.lnk".into(),
                })
                .unwrap(),
            ),
            (
                host::PATH_LOCALIZED_NAMES,
                serde_json::to_value(PathLocalizedNamesParams {
                    dir_path: ".".into(),
                })
                .unwrap(),
            ),
            (
                host::RESOURCE_UPLOAD,
                serde_json::to_value(ResourceUploadParams {
                    resource_id: "denied-upload".into(),
                    file_path: "secret.bin".into(),
                    max_size: None,
                })
                .unwrap(),
            ),
        ];

        for (method, payload) in denied_calls {
            let err = call_host_json(&handler, method, payload)
                .await
                .expect_err(&format!("未授权调用 {method} 必须返回 PERMISSION_DENIED"));
            assert_eq!(
                err.code,
                codes::PERMISSION_DENIED,
                "method={method} 期望 PERMISSION_DENIED，实际为 {err:?}"
            );
        }

        // 基础能力（含 5 个 App* 路径、theme、i18n、log、capabilities、parameter.count_user/has_system、icon.get）无需权限即可调用
        for app_kind in [
            KnownPath::AppDataDir,
            KnownPath::AppLogDir,
            KnownPath::AppIconCacheDir,
            KnownPath::AppConfigDir,
            KnownPath::AppCacheDir,
        ] {
            let res = call_host_json(
                &handler,
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams { kind: app_kind }).unwrap(),
            )
            .await;
            assert!(res.is_ok(), "基础路径 {app_kind:?} 应允许: {res:?}");
        }
        assert!(
            call_host_json(&handler, host::GET_THEME, Value::Null)
                .await
                .is_ok()
        );
        assert!(
            call_host_json(&handler, host::THEME_GET_SYSTEM, Value::Null)
                .await
                .is_ok()
        );
        assert!(
            call_host_json(&handler, host::GET_LOCALE, Value::Null)
                .await
                .is_ok()
        );
        assert!(
            call_host_json(&handler, host::PLATFORM_CAPABILITIES, Value::Null)
                .await
                .is_ok()
        );
        assert!(
            call_host_json(
                &handler,
                host::LOG,
                serde_json::to_value(LogParams {
                    level: "info".into(),
                    message: "ok".into(),
                })
                .unwrap(),
            )
            .await
            .is_ok()
        );
        assert!(
            call_host_json(
                &handler,
                host::ICON_GET,
                serde_json::to_value(IconRequestParams {
                    request: IconRequest::Extension(".txt".into()),
                })
                .unwrap(),
            )
            .await
            .is_ok()
        );
        assert!(
            call_host_json(
                &handler,
                host::PARAMETER_COUNT_USER,
                serde_json::to_value(ParameterTemplateParams {
                    template: "hello {}".into(),
                })
                .unwrap(),
            )
            .await
            .is_ok()
        );
        assert!(
            call_host_json(
                &handler,
                host::PARAMETER_HAS_SYSTEM,
                serde_json::to_value(ParameterTemplateParams {
                    template: "hello {clip}".into(),
                })
                .unwrap(),
            )
            .await
            .is_ok()
        );
        assert!(
            call_host_json(
                &handler,
                host::SDK_CONFIG_UPDATE,
                serde_json::to_value(SdkConfigUpdateParams {
                    config: PluginSdkConfig::default(),
                })
                .unwrap(),
            )
            .await
            .is_ok()
        );
        assert!(
            call_host_json(
                &handler,
                host::APP_ICON_PATH,
                serde_json::to_value(AppIconPathParams {
                    name: "settings".into(),
                })
                .unwrap(),
            )
            .await
            .is_ok()
        );

        // 授予全部 8 类权限后，权限门控均放行
        let all_perms = HashSet::from([
            PluginPermission::Shell,
            PluginPermission::Elevation,
            PluginPermission::Model,
            PluginPermission::Clipboard,
            PluginPermission::Window,
            PluginPermission::Apps,
            PluginPermission::Events,
            PluginPermission::PathExternal,
        ]);
        let (api2, granted_handler) = test_handler_with(all_perms, None, None, None);
        granted_handler.attach_event_sink(Arc::new(NoopSink));
        for (method, payload) in [
            (
                host::SHELL_OPEN,
                serde_json::to_value(ShellOpenParams {
                    target: OpenTarget::Url("https://example.com".into()),
                })
                .unwrap(),
            ),
            (
                host::SHELL_EXECUTE_ELEVATION,
                serde_json::to_value(ShellExecuteElevationParams {
                    path: "cmd.exe".into(),
                })
                .unwrap(),
            ),
            (host::MODEL_LIST, Value::Null),
            (
                host::MODEL_INFO,
                serde_json::to_value(ModelInfoParams {
                    model_id: "stub/chat".into(),
                })
                .unwrap(),
            ),
            (
                host::CLIPBOARD_SET_TEXT,
                serde_json::to_value(ClipboardSetTextParams { text: "hi".into() }).unwrap(),
            ),
            (
                host::WINDOW_ACTIVATE_BY_PID,
                serde_json::to_value(WindowActivateParams { pid: 1234 }).unwrap(),
            ),
            (host::APP_ENUMERATE, Value::Null),
            (
                host::HOTKEY_SUBSCRIBE,
                serde_json::to_value(HotkeySubscribeParams {
                    id: "hk-ok".into(),
                    filter: HotkeyEventFilter::All,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDesktop,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserAppDataLocal,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDocuments,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserDownloads,
                })
                .unwrap(),
            ),
            (
                host::PATH_RESOLVE,
                serde_json::to_value(PathResolveParams {
                    kind: KnownPath::UserHome,
                })
                .unwrap(),
            ),
        ] {
            let res = call_host_json(&granted_handler, method, payload).await;
            assert!(res.is_ok(), "已授权 {method} 应放行: {res:?}");
        }

        api.unregister("com.test.timer");
        api2.unregister("com.test.timer");
    }

    #[tokio::test]
    async fn quotas_reject_excess_timers_notifications_and_oversized_upload() {
        use crate::core::host::NoopHost;
        use hare_plugin_api::CandidateId;
        use hare_plugin_api::services::window::MonitorInfo;
        use std::collections::HashSet;

        struct RecordingHost {
            inner: NoopHost,
            notifications: parking_lot::Mutex<Vec<(String, String)>>,
        }

        impl Host for RecordingHost {
            fn hide_main_window(&self) {
                self.inner.hide_main_window();
            }
            fn show_main_window(&self) {
                self.inner.show_main_window();
            }
            fn is_main_window_visible(&self) -> bool {
                self.inner.is_main_window_visible()
            }
            fn set_main_window_position(&self, x: i32, y: i32) {
                self.inner.set_main_window_position(x, y);
            }
            fn main_window_position(&self) -> Option<(i32, i32)> {
                self.inner.main_window_position()
            }
            fn monitor_info(&self) -> Vec<MonitorInfo> {
                self.inner.monitor_info()
            }
            fn show_settings_target(&self, _target: crate::core::host::SettingsNavigationTarget) {}
            fn hide_settings_window(&self) {}
            fn set_settings_window_title(&self, _title: &str) {}
            fn notify(&self, title: &str, body: &str) {
                self.notifications
                    .lock()
                    .push((title.to_string(), body.to_string()));
            }
            fn exit(&self) {}
            fn emit_session_state(&self, _event: crate::core::session_state::SessionStateEvent) {}
            fn emit_candidates_ready(&self) {}
            fn emit_config_changed(&self, _c: &str, _t: &str) {}
            fn emit_inspector_state_updated(&self) {}
            fn emit_icon_updated(&self, _g: u64, _id: CandidateId, _icon: &str) {}
            fn emit_plugin_installed(&self, _p: &str, _n: &str, _v: &str) {}
            fn emit_plugin_uninstalled(&self, _p: &str) {}
            fn emit_plugin_state_changed(
                &self,
                _p: &str,
                _s: hare_plugin_api::PluginRuntimeState,
                _e: bool,
            ) {
            }
            fn emit_update_state_changed(&self) {}
            fn tray_set_visible(&self, _v: bool) {}
            fn tray_update_language(&self) {}
            fn tray_set_game_mode(&self, _c: bool) {}
            fn tray_set_update_available(&self, _v: Option<&str>) {}
        }

        let tmp = tempfile::tempdir().unwrap();
        let rec_host = Arc::new(RecordingHost {
            inner: NoopHost::default(),
            notifications: parking_lot::Mutex::new(Vec::new()),
        });
        let (api, handler) = test_handler_with_paths(
            HashSet::from([PluginPermission::PathExternal]),
            None,
            Some(rec_host.clone()),
            None,
            Some(tmp.path().join("storage")),
            Some(tmp.path().join("cache")),
        );
        handler.attach_event_sink(Arc::new(NoopSink));

        // 1. 第 33 个活跃定时器返回 codes::QUOTA_EXCEEDED；取消 1 个后可再次创建
        let mut timer_ids = Vec::new();
        for i in 0..32 {
            let v = call_host_json(
                &handler,
                host::TIMER_SET_INTERVAL,
                json!({ "intervalMs": 1000 }),
            )
            .await
            .unwrap_or_else(|e| panic!("第 {i} 个定时器应成功: {e:?}"));
            timer_ids.push(v.as_u64().unwrap());
        }
        let err = call_host_json(
            &handler,
            host::TIMER_SET_TIMEOUT,
            json!({ "delayMs": 1000 }),
        )
        .await
        .expect_err("第 33 个定时器必须返回 QUOTA_EXCEEDED");
        assert_eq!(err.code, codes::QUOTA_EXCEEDED);

        call_host_json(&handler, host::TIMER_CANCEL, json!({ "id": timer_ids[0] }))
            .await
            .expect("取消定时器应释放配额");
        assert!(
            call_host_json(
                &handler,
                host::TIMER_SET_TIMEOUT,
                json!({ "delayMs": 5000 })
            )
            .await
            .is_ok()
        );
        call_host_json(&handler, host::TIMER_CANCEL_ALL, json!({}))
            .await
            .unwrap();

        // 2. 短时间第 4 条 host/notify 返回 codes::QUOTA_EXCEEDED，且标题携带插件名来源标识
        for i in 0..3 {
            let ok = call_host_json(
                &handler,
                host::NOTIFY,
                serde_json::to_value(NotifyParams {
                    title: format!("Alert {i}"),
                    message: "body".into(),
                })
                .unwrap(),
            )
            .await;
            assert!(ok.is_ok(), "突发前 3 条通知应放行: {ok:?}");
        }
        let notify_err = call_host_json(
            &handler,
            host::NOTIFY,
            serde_json::to_value(NotifyParams {
                title: "Alert 3".into(),
                message: "body".into(),
            })
            .unwrap(),
        )
        .await
        .expect_err("短时间第 4 条通知必须返回 QUOTA_EXCEEDED");
        assert_eq!(notify_err.code, codes::QUOTA_EXCEEDED);
        let recorded = rec_host.notifications.lock().clone();
        assert_eq!(recorded.len(), 3);
        assert!(
            recorded[0].0.contains("Test Plugin"),
            "通知标题必须携带插件名来源标识，实际: {:?}",
            recorded[0].0
        );

        // 3. resource.upload 传 maxSize=None 且文件 > 16 MiB 返回 codes::QUOTA_EXCEEDED
        let large_file = tmp.path().join("over-16mib.bin");
        let f = std::fs::File::create(&large_file).unwrap();
        f.set_len(16 * 1024 * 1024 + 1).unwrap();
        let upload_err = call_host_json(
            &handler,
            host::RESOURCE_UPLOAD,
            serde_json::to_value(ResourceUploadParams {
                resource_id: "too-big".into(),
                file_path: large_file.to_string_lossy().to_string(),
                max_size: None,
            })
            .unwrap(),
        )
        .await
        .expect_err("超过 16 MiB 默认上限必须返回 QUOTA_EXCEEDED");
        assert_eq!(upload_err.code, codes::QUOTA_EXCEEDED);

        // 4. 单插件磁盘配额超限经 resource.put / cache.put 返回 codes::QUOTA_EXCEEDED
        api.set_plugin_disk_quota_for_test(1024);
        call_host_json(
            &handler,
            host::RESOURCE_PUT,
            serde_json::to_value(ResourcePutParams {
                resource_id: "r1".into(),
                bytes_b64: STANDARD.encode(vec![1u8; 700]),
            })
            .unwrap(),
        )
        .await
        .expect("700B resource.put 应成功");
        let quota_err = call_host_json(
            &handler,
            host::CACHE_PUT,
            serde_json::to_value(CachePutParams {
                domain: "d".into(),
                key: "k".into(),
                bytes_b64: STANDARD.encode(vec![2u8; 400]),
            })
            .unwrap(),
        )
        .await
        .expect_err("合计超过磁盘配额必须返回 QUOTA_EXCEEDED");
        assert_eq!(quota_err.code, codes::QUOTA_EXCEEDED);

        api.unregister("com.test.timer");
    }

    #[tokio::test]
    async fn quotas_reject_excess_subscriptions_and_concurrent_model_calls() {
        use hare_plugin_api::services::hotkey::types::HotkeyEventFilter;
        use hare_plugin_api::services::model::{
            ModelChatResponse, ModelEmbeddingResponse, ModelError, ModelInfo, ModelService,
            ModelSimilarityResponse,
        };
        use hare_plugin_protocol::PluginPermission;
        use std::collections::HashSet;
        use tokio::sync::Notify;

        struct BlockingModelService {
            entered: Arc<Notify>,
            proceed: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl ModelService for BlockingModelService {
            fn list_models(&self) -> Vec<ModelInfo> {
                vec![]
            }
            fn model_info(&self, _model_id: &str) -> Option<ModelInfo> {
                None
            }
            async fn chat(&self, req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
                self.entered.notify_one();
                self.proceed.notified().await;
                Ok(ModelChatResponse {
                    model_id: req.model_id,
                    content: "ok".into(),
                    finish_reason: Some("stop".into()),
                    tool_calls: vec![],
                    usage: None,
                    thinking_blocks: vec![],
                })
            }
            async fn stream_chat(
                &self,
                _req: ModelChatRequest,
                _tx: tokio::sync::mpsc::Sender<hare_plugin_api::services::model::ModelStreamChunk>,
            ) -> Result<(), ModelError> {
                Err(ModelError::NotSupported)
            }
            async fn embedding(
                &self,
                _req: ModelEmbeddingRequest,
            ) -> Result<ModelEmbeddingResponse, ModelError> {
                Err(ModelError::NotSupported)
            }
            async fn similarity(
                &self,
                _req: ModelSimilarityRequest,
            ) -> Result<ModelSimilarityResponse, ModelError> {
                Err(ModelError::NotSupported)
            }
        }

        let entered = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let model_svc = Arc::new(BlockingModelService {
            entered: entered.clone(),
            proceed: proceed.clone(),
        });

        let (api, handler) = test_handler_with(
            HashSet::from([PluginPermission::Events, PluginPermission::Model]),
            None,
            None,
            Some(model_svc),
        );
        let handler = Arc::new(handler);
        handler.attach_event_sink(Arc::new(NoopSink));

        // 1. 单族订阅上限 16：第 17 个返回 QUOTA_EXCEEDED，其他族互不干扰
        for i in 0..16 {
            call_host_json(
                &handler,
                host::HOTKEY_SUBSCRIBE,
                serde_json::to_value(HotkeySubscribeParams {
                    id: format!("hk-{i}"),
                    filter: HotkeyEventFilter::All,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        }
        let sub_err = call_host_json(
            &handler,
            host::HOTKEY_SUBSCRIBE,
            serde_json::to_value(HotkeySubscribeParams {
                id: "hk-16".into(),
                filter: HotkeyEventFilter::All,
            })
            .unwrap(),
        )
        .await
        .expect_err("第 17 个 hotkey 订阅必须返回 QUOTA_EXCEEDED");
        assert_eq!(sub_err.code, codes::QUOTA_EXCEEDED);
        assert!(
            call_host_json(
                &handler,
                host::FOCUS_SUBSCRIBE,
                serde_json::to_value(FocusSubscribeParams { id: "fc-0".into() }).unwrap(),
            )
            .await
            .is_ok()
        );
        call_host_json(
            &handler,
            host::HOTKEY_UNSUBSCRIBE,
            serde_json::to_value(HotkeyUnsubscribeParams { id: "hk-0".into() }).unwrap(),
        )
        .await
        .unwrap();
        assert!(
            call_host_json(
                &handler,
                host::HOTKEY_SUBSCRIBE,
                serde_json::to_value(HotkeySubscribeParams {
                    id: "hk-new".into(),
                    filter: HotkeyEventFilter::All,
                })
                .unwrap(),
            )
            .await
            .is_ok()
        );

        // 2. 并发 model.* 上限 4：第 5 个立即返回 QUOTA_EXCEEDED
        let chat_payload = json!({
            "modelId": "stub/chat",
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let mut inflight = Vec::new();
        for _ in 0..4 {
            let h = handler.clone();
            let p = chat_payload.clone();
            let fut =
                crate::runtime::spawn(async move { call_host_json(&h, host::MODEL_CHAT, p).await });
            inflight.push(fut);
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("model chat should enter");
        }
        let fifth_err = call_host_json(&handler, host::MODEL_CHAT, chat_payload.clone())
            .await
            .expect_err("第 5 个并发 model.chat 必须返回 QUOTA_EXCEEDED");
        assert_eq!(fifth_err.code, codes::QUOTA_EXCEEDED);

        proceed.notify_waiters();
        for task in inflight {
            assert!(task.await.unwrap().is_ok());
        }
        // 全部完成后释放信号量，下一次调用恢复正常（再唤醒一次）
        let h2 = handler.clone();
        let next_task = crate::runtime::spawn(async move {
            call_host_json(&h2, host::MODEL_CHAT, chat_payload).await
        });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        proceed.notify_waiters();
        assert!(next_task.await.unwrap().is_ok());

        api.unregister("com.test.timer");
    }

    #[tokio::test]
    async fn parameter_resolve_uses_snapshot_provider_when_snapshot_is_none() {
        use hare_plugin_protocol::PluginPermission;
        use std::collections::HashSet;

        let provider: SnapshotProvider = Arc::new(|| {
            let mut snap = ParameterSnapshot::empty();
            snap.insert("clipboard".to_string(), "session-clip".to_string());
            snap.insert("hwnd".to_string(), "4242".to_string());
            snap
        });

        let (api, handler) = test_handler_with(
            HashSet::from([PluginPermission::Clipboard]),
            Some(provider),
            None,
            None,
        );

        let out = call_host_json(
            &handler,
            host::PARAMETER_RESOLVE,
            serde_json::to_value(ParameterResolveParams {
                template: "{clip}:{hwnd}:{}".into(),
                user_args: vec!["arg1".into()],
                snapshot: None,
            })
            .unwrap(),
        )
        .await
        .expect("snapshot=None 时应从 snapshot_provider 拉取真实快照");
        assert_eq!(out, json!("session-clip:4242:arg1"));

        let mut explicit = ParameterSnapshot::empty();
        explicit.insert("clipboard".to_string(), "explicit-clip".to_string());
        let out_explicit = call_host_json(
            &handler,
            host::PARAMETER_RESOLVE,
            serde_json::to_value(ParameterResolveParams {
                template: "{clip}:{}".into(),
                user_args: vec!["arg2".into()],
                snapshot: Some(explicit),
            })
            .unwrap(),
        )
        .await
        .expect("显式传入 snapshot 时应透传");
        assert_eq!(out_explicit, json!("explicit-clip:arg2"));

        api.unregister("com.test.timer");
    }

    #[test]
    fn notify_bucket_refills_one_per_five_seconds_and_caps_at_burst_three() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::with_start(NOTIFY_BURST_CAPACITY, NOTIFY_REFILL_INTERVAL, t0);

        assert!(bucket.try_acquire(t0));
        assert!(bucket.try_acquire(t0 + Duration::from_millis(10)));
        assert!(bucket.try_acquire(t0 + Duration::from_millis(20)));
        assert!(!bucket.try_acquire(t0 + Duration::from_secs(4)));

        // 满 5 秒后补充 1 条
        assert!(bucket.try_acquire(t0 + Duration::from_secs(5)));
        assert!(!bucket.try_acquire(t0 + Duration::from_secs(6)));

        // 经过 30 秒后最多恢复至突发上限 3
        let t_idle = t0 + Duration::from_secs(35);
        assert!(bucket.try_acquire(t_idle));
        assert!(bucket.try_acquire(t_idle));
        assert!(bucket.try_acquire(t_idle));
        assert!(!bucket.try_acquire(t_idle));
    }

    #[test]
    fn log_rate_limiter_suppresses_burst_overflow_and_truncates_utf8_safely() {
        let t0 = Instant::now();
        let mut limiter = LogRateLimiter::with_start(LOG_BURST_CAPACITY, LOG_REFILL_INTERVAL, t0);

        // 突发 30 条全部放行，无抑制计数。
        for _ in 0..LOG_BURST_CAPACITY {
            assert_eq!(limiter.acquire(t0), Some(0));
        }
        // 超出突发上限后连续 5 条被抑制。
        for _ in 0..5 {
            assert_eq!(limiter.acquire(t0 + Duration::from_millis(50)), None);
        }
        // 满 200ms 补充 1 枚令牌后放行并一次性上报累计抑制 5 条，随后计数清零。
        assert_eq!(limiter.acquire(t0 + Duration::from_millis(200)), Some(5));
        assert_eq!(limiter.acquire(t0 + Duration::from_millis(400)), Some(0));

        // 未超限零拷贝返回借用切片。
        let short = truncate_plugin_log_message("短日志", 16);
        assert!(matches!(short, Cow::Borrowed("短日志")));

        // 多字节中文在非字符边界截断时安全回退到合法 UTF-8 边界。
        let long = "汉".repeat(2000); // 6000 字节 > 4 KiB
        let truncated = truncate_plugin_log_message(&long, MAX_PLUGIN_LOG_MESSAGE_BYTES);
        assert!(matches!(truncated, Cow::Owned(_)));
        assert!(truncated.contains("[已截断，原长 6000 字节]"));
        assert!(truncated.starts_with(&"汉".repeat(MAX_PLUGIN_LOG_MESSAGE_BYTES / 3)));
    }

    #[tokio::test]
    async fn oneshot_timer_firing_frees_quota_slot() {
        let (api, handler) = test_handler();
        handler.attach_event_sink(Arc::new(NoopSink));

        for _ in 0..32 {
            call_host_json(&handler, host::TIMER_SET_TIMEOUT, json!({ "delayMs": 10 }))
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            call_host_json(&handler, host::TIMER_SET_TIMEOUT, json!({ "delayMs": 100 }))
                .await
                .is_ok(),
            "一次性定时器触发后必须自动释放配额槽"
        );
        call_host_json(&handler, host::TIMER_CANCEL_ALL, json!({}))
            .await
            .unwrap();
        api.unregister("com.test.timer");
    }

    #[tokio::test]
    async fn concurrent_cancel_all_and_timer_creation_never_desyncs_quota() {
        use hare_plugin_api::services::timer::{TimerId, TimerManager, TimerMode};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use tokio::sync::Notify;

        struct RacingTimerManager {
            next_id: AtomicU64,
            active_ids: parking_lot::Mutex<HashSet<TimerId>>,
            gate_set: AtomicBool,
            set_entered: Arc<Notify>,
            set_proceed: Arc<Notify>,
            gate_cancel_all: AtomicBool,
            cancel_entered: Arc<Notify>,
            cancel_proceed: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl TimerManager for RacingTimerManager {
            fn allocate_id(&self) -> TimerId {
                TimerId::new(self.next_id.fetch_add(1, Ordering::SeqCst))
            }

            async fn set_timer_with_id(
                &self,
                id: TimerId,
                _delay: Duration,
                _mode: TimerMode,
                _callback: TimerCallback,
            ) -> Result<(), HostApiError> {
                if self.gate_set.swap(false, Ordering::SeqCst) {
                    self.set_entered.notify_one();
                    self.set_proceed.notified().await;
                }
                self.active_ids.lock().insert(id);
                Ok(())
            }

            async fn cancel_timer(&self, id: TimerId) -> Result<(), HostApiError> {
                self.active_ids.lock().remove(&id);
                if self.gate_cancel_all.swap(false, Ordering::SeqCst) {
                    self.cancel_entered.notify_one();
                    self.cancel_proceed.notified().await;
                }
                Ok(())
            }

            async fn cancel_all(&self) -> Result<(), HostApiError> {
                self.active_ids.lock().clear();
                Ok(())
            }
        }

        let set_entered = Arc::new(Notify::new());
        let set_proceed = Arc::new(Notify::new());
        let cancel_entered = Arc::new(Notify::new());
        let cancel_proceed = Arc::new(Notify::new());
        let timer_mgr = Arc::new(RacingTimerManager {
            next_id: AtomicU64::new(1),
            active_ids: parking_lot::Mutex::new(HashSet::new()),
            gate_set: AtomicBool::new(false),
            set_entered: set_entered.clone(),
            set_proceed: set_proceed.clone(),
            gate_cancel_all: AtomicBool::new(false),
            cancel_entered: cancel_entered.clone(),
            cancel_proceed: cancel_proceed.clone(),
        });

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(TestThemeProvider);
        let api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(timer_mgr.clone())
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("构建测试 HostApi 失败"),
        );
        let plugin_id = "com.test.cancel_race".to_string();
        api.register(&plugin_id, PluginSdkConfig::default());
        let i18n = I18nManager::load(std::path::PathBuf::from("nonexistent-locales"));
        let handler = Arc::new(PluginHostCallHandler::new(
            api.clone(),
            plugin_id.clone(),
            "Cancel Race".to_string(),
            None,
            i18n,
            HashSet::new(),
            None,
        ));
        handler.attach_event_sink(Arc::new(NoopSink));

        // 场景 A：先建一个已有定时器，再让 `cancel_all` 暂停在 `cancel_all_timers().await` 返回前，并发发起 `set_timeout`
        call_host_json(
            &handler,
            host::TIMER_SET_TIMEOUT,
            json!({ "delayMs": 1000 }),
        )
        .await
        .unwrap();
        timer_mgr.gate_cancel_all.store(true, Ordering::SeqCst);

        let h_cancel = handler.clone();
        let cancel_task = crate::runtime::spawn(async move {
            call_host_json(&h_cancel, host::TIMER_CANCEL_ALL, json!({})).await
        });
        tokio::time::timeout(Duration::from_secs(2), cancel_entered.notified())
            .await
            .expect("cancel_all should enter TimerManager");

        let create_during_cancel = call_host_json(
            &handler,
            host::TIMER_SET_TIMEOUT,
            json!({ "delayMs": 1000 }),
        )
        .await;
        cancel_proceed.notify_one();
        cancel_task.await.unwrap().unwrap();

        let tracked_after_a = handler.sink_state.lock().timers.active.len();
        let live_after_a = timer_mgr.active_ids.lock().len();
        assert_eq!(
            tracked_after_a, live_after_a,
            "场景 A 后追踪计数({tracked_after_a})必须与底层活跃定时器计数({live_after_a})一致，创建结果={create_during_cancel:?}"
        );
        if create_during_cancel.is_ok() {
            assert_eq!(live_after_a, 1);
            call_host_json(&handler, host::TIMER_CANCEL_ALL, json!({}))
                .await
                .unwrap();
        } else {
            assert_eq!(live_after_a, 0);
        }

        // 场景 B：`set_timeout` 与 `set_interval` 先进入 TimerManager 并挂起，期间 `cancel_all` 执行完成，随后恢复
        for (method, payload) in [
            (host::TIMER_SET_TIMEOUT, json!({ "delayMs": 1000 })),
            (host::TIMER_SET_INTERVAL, json!({ "intervalMs": 1000 })),
        ] {
            timer_mgr.gate_set.store(true, Ordering::SeqCst);
            let h_set = handler.clone();
            let set_task =
                crate::runtime::spawn(async move { call_host_json(&h_set, method, payload).await });
            tokio::time::timeout(Duration::from_secs(2), set_entered.notified())
                .await
                .expect("timer creation should enter TimerManager");

            call_host_json(&handler, host::TIMER_CANCEL_ALL, json!({}))
                .await
                .unwrap();
            set_proceed.notify_one();
            let set_res = set_task.await.unwrap();
            assert!(
                set_res.is_err(),
                "跨越并发 cancel_all 的 {method} 注册必须回滚并报错: {set_res:?}"
            );
            assert_eq!(handler.sink_state.lock().timers.active.len(), 0);
            assert_eq!(timer_mgr.active_ids.lock().len(), 0);
        }

        // 验证 32 配额仍完整可用且第 33 个准确返回 QUOTA_EXCEEDED
        for i in 0..32 {
            call_host_json(
                &handler,
                host::TIMER_SET_TIMEOUT,
                json!({ "delayMs": 1000 }),
            )
            .await
            .unwrap_or_else(|e| panic!("并发恢复后第 {i} 个定时器应成功: {e:?}"));
        }
        assert_eq!(timer_mgr.active_ids.lock().len(), 32);
        let over = call_host_json(
            &handler,
            host::TIMER_SET_TIMEOUT,
            json!({ "delayMs": 1000 }),
        )
        .await
        .expect_err("第 33 个定时器必须返回 QUOTA_EXCEEDED");
        assert_eq!(over.code, codes::QUOTA_EXCEEDED);

        call_host_json(&handler, host::TIMER_CANCEL_ALL, json!({}))
            .await
            .unwrap();
        api.unregister(&plugin_id);
    }

    /// Review Focus #2：校验 `host/model.info`、`host/model.stream_chat` 与 `host/model.stream_cancel`
    /// 的权限门控、4 路并发上限、显式取消、`detach_event_sink` 清理及慢消费 `notify_reliable` 返回错误时即时中止流并释放并发许可。
    #[tokio::test]
    async fn model_info_and_stream_chat_enforce_permission_quota_cancel_and_cleanup() {
        use hare_plugin_api::services::model::{
            ModelChatResponse, ModelEmbeddingResponse, ModelError, ModelInfo, ModelKind,
            ModelService, ModelSimilarityResponse,
        };
        use hare_plugin_protocol::PluginPermission;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::sync::Notify;

        struct ScriptedStreamModelService {
            entered: Arc<Notify>,
            dropped: Arc<AtomicUsize>,
            send_chunks_then_hang: AtomicBool,
        }

        #[async_trait::async_trait]
        impl ModelService for ScriptedStreamModelService {
            fn list_models(&self) -> Vec<ModelInfo> {
                vec![self.model_info("demo/stream-model").unwrap()]
            }

            fn model_info(&self, model_id: &str) -> Option<ModelInfo> {
                (model_id == "demo/stream-model").then(|| ModelInfo {
                    model_id: "demo/stream-model".into(),
                    name: "Stream Model".into(),
                    kind: ModelKind::Chat {
                        context_window: None,
                        max_output: None,
                        supports_stream: true,
                        capabilities: vec![],
                    },
                    provider: "demo".into(),
                    provider_name: "Demo".into(),
                })
            }

            async fn chat(&self, _req: ModelChatRequest) -> Result<ModelChatResponse, ModelError> {
                Err(ModelError::NotSupported)
            }

            async fn stream_chat(
                &self,
                _req: ModelChatRequest,
                tx: tokio::sync::mpsc::Sender<ModelStreamChunk>,
            ) -> Result<(), ModelError> {
                struct DropCounter(Arc<AtomicUsize>);
                impl Drop for DropCounter {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let _counter = DropCounter(Arc::clone(&self.dropped));
                self.entered.notify_one();
                if self.send_chunks_then_hang.load(Ordering::SeqCst) {
                    let _ = tx.send(ModelStreamChunk::Delta("chunk-1".into())).await;
                }
                std::future::pending::<()>().await;
                Ok(())
            }

            async fn embedding(
                &self,
                _req: ModelEmbeddingRequest,
            ) -> Result<ModelEmbeddingResponse, ModelError> {
                Err(ModelError::NotSupported)
            }

            async fn similarity(
                &self,
                _req: ModelSimilarityRequest,
            ) -> Result<ModelSimilarityResponse, ModelError> {
                Err(ModelError::NotSupported)
            }
        }

        struct ToggleFailReliableSink {
            fail_reliable: AtomicBool,
            events: parking_lot::Mutex<Vec<ModelStreamChunkEvent>>,
        }

        #[async_trait::async_trait]
        impl PluginEventSink for ToggleFailReliableSink {
            fn notify(&self, _method: &str, _params: Option<Box<RawValue>>) {}

            async fn notify_reliable(
                &self,
                method: &str,
                params: Option<Box<RawValue>>,
            ) -> Result<(), String> {
                if self.fail_reliable.load(Ordering::SeqCst) {
                    return Err("slow consumer timed out".to_string());
                }
                if method == event::MODEL_STREAM_CHUNK {
                    let ev: ModelStreamChunkEvent = parse_raw(params.as_deref()).unwrap();
                    self.events.lock().push(ev);
                }
                Ok(())
            }
        }

        let entered = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicUsize::new(0));
        let svc = Arc::new(ScriptedStreamModelService {
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
            send_chunks_then_hang: AtomicBool::new(true),
        });

        // 1. 缺 Model 权限拒绝 model.info 与 model.stream_chat
        let (api_denied, denied_handler) =
            test_handler_with(HashSet::new(), None, None, Some(svc.clone()));
        denied_handler.attach_event_sink(Arc::new(NoopSink));
        let info_denied = call_host_json(
            &denied_handler,
            host::MODEL_INFO,
            json!({ "modelId": "demo/stream-model" }),
        )
        .await
        .unwrap_err();
        assert_eq!(info_denied.code, codes::PERMISSION_DENIED);
        let stream_denied = call_host_json(
            &denied_handler,
            host::MODEL_STREAM_CHAT,
            json!({
                "streamId": "s0",
                "modelId": "demo/stream-model",
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(stream_denied.code, codes::PERMISSION_DENIED);
        api_denied.unregister("com.test.timer");

        // 2. 授权后查询 model.info，占满 4 路流式并发，第 5 路返回 QUOTA_EXCEEDED
        let (api, handler) = test_handler_with(
            HashSet::from([PluginPermission::Model]),
            None,
            None,
            Some(svc.clone()),
        );
        let sink = Arc::new(ToggleFailReliableSink {
            fail_reliable: AtomicBool::new(false),
            events: parking_lot::Mutex::new(Vec::new()),
        });
        handler.attach_event_sink(sink.clone());

        let info_val = call_host_json(
            &handler,
            host::MODEL_INFO,
            json!({ "modelId": "demo/stream-model" }),
        )
        .await
        .unwrap();
        assert_eq!(info_val["modelId"], "demo/stream-model");
        let missing_info = call_host_json(
            &handler,
            host::MODEL_INFO,
            json!({ "modelId": "demo/nonexistent" }),
        )
        .await
        .unwrap();
        assert!(missing_info.is_null());

        for i in 0..4 {
            call_host_json(
                &handler,
                host::MODEL_STREAM_CHAT,
                json!({
                    "streamId": format!("s-{i}"),
                    "modelId": "demo/stream-model",
                    "messages": [{ "role": "user", "content": "hi" }]
                }),
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("stream task should enter ModelService::stream_chat");
        }
        assert_eq!(handler.model_semaphore.available_permits(), 0);

        let fifth_err = call_host_json(
            &handler,
            host::MODEL_STREAM_CHAT,
            json!({
                "streamId": "s-4",
                "modelId": "demo/stream-model",
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(fifth_err.code, codes::QUOTA_EXCEEDED);

        // 3. 显式 stream_cancel 立即中止 s-0 并释放 1 个许可
        call_host_json(
            &handler,
            host::MODEL_STREAM_CANCEL,
            json!({ "streamId": "s-0" }),
        )
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while handler.model_semaphore.available_permits() < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "stream_cancel 应在超时前释放信号量许可"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(dropped.load(Ordering::SeqCst), 1);

        // 4. detach_event_sink 立即中止其余 3 条流并全部释放许可
        handler.detach_event_sink().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while handler.model_semaphore.available_permits() < MAX_CONCURRENT_MODEL_CALLS {
            assert!(
                tokio::time::Instant::now() < deadline,
                "detach_event_sink 应中止所有活跃流并释放全部 4 个许可"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(dropped.load(Ordering::SeqCst), 4);
        assert!(handler.sink_state.lock().active_model_streams.is_empty());

        // 5. 慢消费（notify_reliable 返回 Err）立即中止上游流并释放许可，绝不泄漏
        sink.fail_reliable.store(true, Ordering::SeqCst);
        handler.attach_event_sink(sink.clone());
        call_host_json(
            &handler,
            host::MODEL_STREAM_CHAT,
            json!({
                "streamId": "s-slow",
                "modelId": "demo/stream-model",
                "messages": [{ "role": "user", "content": "hi" }]
            }),
        )
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while dropped.load(Ordering::SeqCst) < 5
            || handler.model_semaphore.available_permits() < MAX_CONCURRENT_MODEL_CALLS
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "慢消费失败应立即中止上游流并归还许可，dropped={}, permits={}",
                dropped.load(Ordering::SeqCst),
                handler.model_semaphore.available_permits()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(handler.sink_state.lock().active_model_streams.is_empty());

        api.unregister("com.test.timer");
    }

    #[tokio::test]
    async fn subscription_reservation_guard_preserves_pending_across_detach_and_protects_newer_generation()
     {
        let (api, handler) =
            test_handler_with(HashSet::from([PluginPermission::Events]), None, None, None);
        handler.attach_event_sink(Arc::new(NoopSink));

        // 1. 预占位后未提交即 Drop：自动回滚 pending_hotkey
        {
            let (_sink, _dropped_guard) = handler
                .reserve_subscription(SubscriptionFamily::Hotkey, "drop-sub")
                .expect("reserve ok");
            assert_eq!(handler.sink_state.lock().subscriptions.pending_hotkey, 1);
        }
        assert_eq!(handler.sink_state.lock().subscriptions.pending_hotkey, 0);

        // 2. 旧代际在途预占位跨越 detach -> attach -> 新代际同名订阅：
        //    - detach 不得清零 pending_hotkey；
        //    - 旧守卫 finish 返回 StaleSupersededByNewer，绝不误删新代际同名订阅；
        //    - 结算后 pending_hotkey 归零。
        let (_old_sink, old_guard) = handler
            .reserve_subscription(SubscriptionFamily::Hotkey, "shared-sub")
            .expect("old reserve ok");
        assert_eq!(handler.sink_state.lock().subscriptions.pending_hotkey, 1);

        handler.detach_event_sink().await;
        assert_eq!(
            handler.sink_state.lock().subscriptions.pending_hotkey,
            1,
            "detach_event_sink 不得清零在途 pending 计数"
        );

        handler.attach_event_sink(Arc::new(NoopSink));
        let (_new_sink, new_guard) = handler
            .reserve_subscription(SubscriptionFamily::Hotkey, "shared-sub")
            .expect("new reserve ok");
        assert_eq!(handler.sink_state.lock().subscriptions.pending_hotkey, 2);
        assert_eq!(
            new_guard.finish("shared-sub".to_string()),
            SubscriptionCommitResult::Committed
        );
        assert_eq!(handler.sink_state.lock().subscriptions.pending_hotkey, 1);
        assert!(
            handler
                .sink_state
                .lock()
                .subscriptions
                .hotkey
                .contains("shared-sub")
        );

        assert_eq!(
            old_guard.finish("shared-sub".to_string()),
            SubscriptionCommitResult::StaleSupersededByNewer,
            "旧代际过期订阅遇到新代际同名订阅时必须返回 StaleSupersededByNewer 以禁止误删新回调"
        );
        assert_eq!(handler.sink_state.lock().subscriptions.pending_hotkey, 0);
        assert!(
            handler
                .sink_state
                .lock()
                .subscriptions
                .hotkey
                .contains("shared-sub"),
            "新代际同名订阅必须完好保留"
        );

        // 3. 若无新代际同名订阅，旧代际过期结算返回 StaleNeedUnregister 以提示清理回调
        let (_old2_sink, old2_guard) = handler
            .reserve_subscription(SubscriptionFamily::Focus, "orphan-sub")
            .expect("old2 reserve ok");
        handler.detach_event_sink().await;
        assert_eq!(
            old2_guard.finish("orphan-sub".to_string()),
            SubscriptionCommitResult::StaleNeedUnregister
        );
        assert_eq!(handler.sink_state.lock().subscriptions.pending_focus, 0);

        api.unregister("com.test.timer");
    }
}
