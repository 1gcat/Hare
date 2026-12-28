//! 宿主推送事件的处理函数注册表。
//!
//! 定时器到期与订阅事件（按键 / 安装 / 焦点）由宿主以 `plugin/*` 通知推送
//! （见 `hare_plugin_protocol::methods::event`），SDK 读任务解析后按
//! 插件内 ID 查表调用注册的处理函数。插件作者经 `HostProxy` 的
//! `set_timeout` / `set_interval` / `subscribe_*` 注册，不直接使用本模块。
//!
//! 为消除 0–1ms 定时器与订阅事件在 RPC 往返前早到导致的丢事件和 oneshot 泄漏：
//! - `subscribe_*` 先注册本地回调再发 RPC（失败回滚）；
//! - `set_timeout` / `set_interval` 在发起 RPC 前持有在途登记计数（`TimerRegGuard`），
//!   早到 `plugin/timer.fired` 暂存至有界缓冲并在 `register_timer` 时立即回放；
//!   一次性定时器回放后不留存于 `TIMERS`。
//!
//! 处理函数在 SDK 读任务上同步调用：必须快速返回，耗时操作请自行 spawn。

use dashmap::DashMap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use hare_plugin_api::services::focus_monitor::FocusEvent;
use hare_plugin_api::services::hotkey::types::HotkeyEvent;
use hare_plugin_api::services::installation_monitor::types::InstallationEvent;
use hare_plugin_api::services::model::ModelStreamChunk;
use hare_plugin_protocol::methods::event;
use hare_plugin_protocol::{
    FocusEventParams, HotkeyEventParams, InstallationEventParams, ModelStreamChunkEvent, RawValue,
    TimerFiredParams, parse_raw,
};
use tokio::sync::mpsc;

/// 定时器到期处理函数：入参为定时器 ID。
pub type TimerHandler = Arc<dyn Fn(u64) + Send + Sync>;
/// 按键事件处理函数。
pub type HotkeyEventHandler = Arc<dyn Fn(HotkeyEvent) + Send + Sync>;
/// 安装监控事件处理函数。
pub type InstallationEventHandler = Arc<dyn Fn(InstallationEvent) + Send + Sync>;
/// 窗口焦点事件处理函数。
pub type FocusEventHandler = Arc<dyn Fn(FocusEvent) + Send + Sync>;

/// 早到定时器事件缓冲上限，防止异常通知造成无界增长。
const MAX_EARLY_TIMERS: usize = 256;
/// 早到定时器事件保留窗口，超时后自动淘汰。
const EARLY_TIMER_TTL: Duration = Duration::from_secs(30);
/// 单条模型流式对话在插件侧的有界缓冲容量，防止慢消费者引发无界内存增长。
pub(crate) const MODEL_STREAM_BUFFER_CAPACITY: usize = 256;

/// 模型流因消费滞后导致有界缓冲满时的取消回调类型（用于触发 `host/model.stream_cancel`）。
pub(crate) type ModelStreamCancelCallback = Arc<dyn Fn() + Send + Sync>;

/// 模型流式对话路由登记项：持有有界通道发送端与溢出取消回调。
///
/// 使用范围：仅限 `events.rs` 与 `host_proxy.rs` 内部使用。
struct ModelStreamEntry {
    /// 投递至 `ModelChatStream` 的有界通道发送端。
    tx: mpsc::Sender<ModelStreamChunk>,
    /// 当有界通道已满时触发的远端取消回调，通知宿主中止上游 LLM 流释放资源。
    on_overflow_cancel: ModelStreamCancelCallback,
}

/// 定时器登记项。
/// 仅本模块内使用，由 register_timer 写入、dispatch / unregister_timer 消费。
struct TimerEntry {
    /// 到期时调用的处理函数。
    handler: TimerHandler,
    /// true = 重复定时器（登记保留至显式取消）；false = 一次性（首次触发后移除登记）。
    repeat: bool,
}

/// 定时器尚未完成本地登记前早到的到期事件计数。
struct EarlyTimerEntry {
    count: usize,
    first_seen: Instant,
}

/// 短期早到定时器事件暂存表（由 `EARLY_TIMERS` 短同步互斥锁守护）。
#[derive(Default)]
struct EarlyTimerBuffer {
    entries: HashMap<u64, EarlyTimerEntry>,
}

impl EarlyTimerBuffer {
    fn prune_expired(&mut self, now: Instant) {
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.first_seen) <= EARLY_TIMER_TTL);
    }

    fn push(&mut self, id: u64) {
        let now = Instant::now();
        self.prune_expired(now);
        if !self.entries.contains_key(&id)
            && self.entries.len() >= MAX_EARLY_TIMERS
            && let Some(oldest_id) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.first_seen)
                .map(|(&k, _)| k)
        {
            self.entries.remove(&oldest_id);
        }
        self.entries
            .entry(id)
            .and_modify(|e| e.count = e.count.saturating_add(1))
            .or_insert(EarlyTimerEntry {
                count: 1,
                first_seen: now,
            });
    }

    fn take_count(&mut self, id: u64) -> usize {
        self.entries.remove(&id).map_or(0, |e| e.count)
    }

    fn remove(&mut self, id: u64) {
        self.entries.remove(&id);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// 定时器登记表（宿主分配的定时器 ID → 登记项）。
static TIMERS: LazyLock<DashMap<u64, TimerEntry>> = LazyLock::new(DashMap::new);
/// 早到定时器暂存表；同时串行化 `register_timer` 与 `dispatch(TIMER_FIRED)` 的查表/写入，消除 TOCTOU。
static EARLY_TIMERS: LazyLock<Mutex<EarlyTimerBuffer>> =
    LazyLock::new(|| Mutex::new(EarlyTimerBuffer::default()));
/// 当前在途定时器创建请求数（`set_timeout` / `set_interval` 从发请求前到登记完成期间 > 0）。
static INFLIGHT_TIMER_REGS: AtomicUsize = AtomicUsize::new(0);

/// 按键事件订阅表（插件内订阅 ID → 处理函数）。
static HOTKEY_SUBS: LazyLock<DashMap<String, HotkeyEventHandler>> = LazyLock::new(DashMap::new);
/// 安装监控订阅表（插件内订阅 ID → 处理函数）。
static INSTALLATION_SUBS: LazyLock<DashMap<String, InstallationEventHandler>> =
    LazyLock::new(DashMap::new);
/// 窗口焦点订阅表（插件内订阅 ID → 处理函数）。
static FOCUS_SUBS: LazyLock<DashMap<String, FocusEventHandler>> = LazyLock::new(DashMap::new);
/// 模型流式对话分片路由表（`stream_id` → 有界通道发送端与溢出取消回调）。
static MODEL_STREAMS: LazyLock<DashMap<String, ModelStreamEntry>> = LazyLock::new(DashMap::new);

/// 在途定时器注册守卫：标记当前存在未完成登记的 `set_timeout`/`set_interval` RPC。
pub(crate) struct TimerRegGuard;

impl Drop for TimerRegGuard {
    fn drop(&mut self) {
        if INFLIGHT_TIMER_REGS.fetch_sub(1, Ordering::AcqRel) == 1
            && let Ok(mut early) = EARLY_TIMERS.lock()
        {
            early.prune_expired(Instant::now());
        }
    }
}

/// 发起 `host/timer.set_*` 前调用，确保早到 `plugin/timer.fired` 被暂存而不丢失。
pub(crate) fn begin_timer_registration() -> TimerRegGuard {
    INFLIGHT_TIMER_REGS.fetch_add(1, Ordering::AcqRel);
    TimerRegGuard
}

/// 登记定时器处理函数，并立即回放此前已早到的匹配到期事件。
/// 参数：id - 宿主返回的定时器 ID；repeat - 是否重复触发；handler - 到期处理函数。
/// 特性：同 ID 重复登记覆盖旧处理函数；一次性定时器若已早到触发则消费后不写入 `TIMERS`。
pub(crate) fn register_timer(id: u64, repeat: bool, handler: TimerHandler) {
    let early_fires = {
        let mut early = EARLY_TIMERS.lock().expect("early timers mutex poisoned");
        let count = early.take_count(id);
        if count == 0 || repeat {
            TIMERS.insert(
                id,
                TimerEntry {
                    handler: Arc::clone(&handler),
                    repeat,
                },
            );
        }
        if repeat { count } else { count.min(1) }
    };
    for _ in 0..early_fires {
        let cb = Arc::clone(&handler);
        guard_call("timer", id, move || cb(id));
    }
}

/// 注销定时器处理函数（取消成功后调用；未登记时为空操作）。
pub(crate) fn unregister_timer(id: u64) {
    let mut early = EARLY_TIMERS.lock().expect("early timers mutex poisoned");
    TIMERS.remove(&id);
    early.remove(id);
}

/// 清空全部定时器处理函数与早到暂存（cancel_all_timers 成功后调用）。
pub(crate) fn clear_timers() {
    let mut early = EARLY_TIMERS.lock().expect("early timers mutex poisoned");
    TIMERS.clear();
    early.clear();
}

/// 判断指定定时器 ID 是否仍登记在 `TIMERS`（用于测试断言无泄漏）。
#[cfg(test)]
pub(crate) fn has_timer(id: u64) -> bool {
    TIMERS.contains_key(&id)
}

/// 登记按键事件订阅处理函数，返回被替换的旧处理函数（若存在）。
pub(crate) fn register_hotkey(
    id: String,
    handler: HotkeyEventHandler,
) -> Option<HotkeyEventHandler> {
    HOTKEY_SUBS.insert(id, handler)
}

/// 注销按键事件订阅处理函数（未登记时为空操作）。
pub(crate) fn unregister_hotkey(id: &str) {
    HOTKEY_SUBS.remove(id);
}

/// 登记安装监控订阅处理函数，返回被替换的旧处理函数（若存在）。
pub(crate) fn register_installation(
    id: String,
    handler: InstallationEventHandler,
) -> Option<InstallationEventHandler> {
    INSTALLATION_SUBS.insert(id, handler)
}

/// 注销安装监控订阅处理函数（未登记时为空操作）。
pub(crate) fn unregister_installation(id: &str) {
    INSTALLATION_SUBS.remove(id);
}

/// 登记窗口焦点订阅处理函数，返回被替换的旧处理函数（若存在）。
pub(crate) fn register_focus(id: String, handler: FocusEventHandler) -> Option<FocusEventHandler> {
    FOCUS_SUBS.insert(id, handler)
}

/// 注销窗口焦点订阅处理函数（未登记时为空操作）。
pub(crate) fn unregister_focus(id: &str) {
    FOCUS_SUBS.remove(id);
}

/// 登记模型流式对话的有界分片接收通道与溢出取消回调（必须在发起 `host/model.stream_chat` RPC 之前调用，防止首片早到丢失）。
///
/// 参数：`stream_id` - 本次流式对话唯一标识；`tx` - 有界分片推送通道发送端；
///       `on_overflow_cancel` - 消费滞后触发通道满时向宿主发送 `host/model.stream_cancel` 的回调。
pub(crate) fn register_model_stream(
    stream_id: String,
    tx: mpsc::Sender<ModelStreamChunk>,
    on_overflow_cancel: ModelStreamCancelCallback,
) {
    MODEL_STREAMS.insert(
        stream_id,
        ModelStreamEntry {
            tx,
            on_overflow_cancel,
        },
    );
}

/// 注销模型流式对话分片通道（流结束、主动取消、启动失败回滚或 Drop 清理时调用）。
/// 参数：`stream_id` - 待注销的流标识。
pub(crate) fn unregister_model_stream(stream_id: &str) {
    MODEL_STREAMS.remove(stream_id);
}

/// 判断指定模型流是否仍登记在 `MODEL_STREAMS`（测试断言无泄漏）。
#[cfg(test)]
pub(crate) fn has_model_stream(stream_id: &str) -> bool {
    MODEL_STREAMS.contains_key(stream_id)
}

/// 返回当前登记的活跃模型流数量（测试断言启动失败回滚无泄漏）。
#[cfg(test)]
pub(crate) fn model_stream_count() -> usize {
    MODEL_STREAMS.len()
}

/// 调用插件注册的处理函数，隔离 panic：单个坏回调记 error 日志，不得杀死 SDK 读任务。
/// 参数：kind - 事件族（日志用）；id - 定时器 ID / 订阅 ID（日志用）；f - 处理函数调用。
fn guard_call(kind: &str, id: impl std::fmt::Display, f: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
        tracing::error!("插件 {kind} 处理函数 panic，已隔离（id={id}）");
    }
}

/// 分发一条宿主推送的通知。
/// 参数：method - 通知方法名（`plugin/*` 推送）；params - 通知载荷。
/// 返回：true = 本模块认识的推送方法（含载荷解析失败的情况），false = 未知方法。
/// 错误：载荷解析失败时静默丢弃（协议层已保证帧合法，字段不符属版本漂移，仅影响该条事件）。
pub(crate) fn dispatch(method: &str, params: Option<&RawValue>) -> bool {
    match method {
        // 定时器到期：一次性定时器触发后移除登记，重复定时器保留至显式取消；
        // 若仍在等待 set_timeout/set_interval 返回 ID，先暂存早到事件。
        event::TIMER_FIRED => {
            if let Ok(p) = parse_raw::<TimerFiredParams>(params) {
                let handler_to_call = {
                    let mut early = EARLY_TIMERS.lock().expect("early timers mutex poisoned");
                    if let Some(entry) = TIMERS.get(&p.id).map(|e| (e.handler.clone(), e.repeat)) {
                        let (handler, repeat) = entry;
                        if !repeat {
                            TIMERS.remove(&p.id);
                        }
                        Some(handler)
                    } else {
                        if INFLIGHT_TIMER_REGS.load(Ordering::Acquire) > 0 {
                            early.push(p.id);
                        }
                        None
                    }
                };
                if let Some(handler) = handler_to_call {
                    let id = p.id;
                    guard_call("timer", id, move || handler(id));
                }
            }
            true
        }
        // 按键事件：按订阅 ID 路由到处理函数。
        event::HOTKEY_EVENT => {
            if let Ok(p) = parse_raw::<HotkeyEventParams>(params) {
                let handler = HOTKEY_SUBS.get(&p.id).map(|h| h.clone());
                if let Some(handler) = handler {
                    let sub_id = p.id.clone();
                    guard_call("hotkey", &sub_id, move || handler(p.event));
                }
            }
            true
        }
        // 安装监控事件：按订阅 ID 路由。
        event::INSTALLATION_EVENT => {
            if let Ok(p) = parse_raw::<InstallationEventParams>(params) {
                let handler = INSTALLATION_SUBS.get(&p.id).map(|h| h.clone());
                if let Some(handler) = handler {
                    let sub_id = p.id.clone();
                    guard_call("installation", &sub_id, move || handler(p.event));
                }
            }
            true
        }
        // 窗口焦点事件：按订阅 ID 路由。
        event::FOCUS_EVENT => {
            if let Ok(p) = parse_raw::<FocusEventParams>(params) {
                let handler = FOCUS_SUBS.get(&p.id).map(|h| h.clone());
                if let Some(handler) = handler {
                    let sub_id = p.id.clone();
                    guard_call("focus", &sub_id, move || handler(p.event));
                }
            }
            true
        }
        // 模型流式分片：按 stream_id 非阻塞投递至有界通道；
        // 终结分片（Done/Error）、接收端已关闭或消费滞后导致通道满时立即注销流，
        // 并在满队溢出时触发远端 `host/model.stream_cancel` 释放宿主上游 LLM 资源。
        event::MODEL_STREAM_CHUNK => {
            if let Ok(p) = parse_raw::<ModelStreamChunkEvent>(params) {
                let is_terminal = matches!(
                    p.chunk,
                    ModelStreamChunk::Done { .. } | ModelStreamChunk::Error(_)
                );
                let entry = if is_terminal {
                    MODEL_STREAMS.remove(&p.stream_id).map(|(_, e)| e)
                } else {
                    MODEL_STREAMS.get(&p.stream_id).map(|e| ModelStreamEntry {
                        tx: e.tx.clone(),
                        on_overflow_cancel: Arc::clone(&e.on_overflow_cancel),
                    })
                };
                if let Some(entry) = entry {
                    match entry.tx.try_send(p.chunk) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            tracing::warn!(
                                stream_id = %p.stream_id,
                                capacity = MODEL_STREAM_BUFFER_CAPACITY,
                                "模型流式分片消费滞后触发有界通道溢出，注销流并通知宿主取消上游生成"
                            );
                            if !is_terminal {
                                MODEL_STREAMS.remove(&p.stream_id);
                            }
                            let cancel_cb = entry.on_overflow_cancel;
                            let sid = p.stream_id.clone();
                            guard_call("model_stream_overflow", &sid, move || cancel_cb());
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            if !is_terminal {
                                MODEL_STREAMS.remove(&p.stream_id);
                            }
                        }
                    }
                }
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::services::installation_monitor::types::{
        InstallationEvent, InstallationEventKind,
    };
    use hare_plugin_protocol::to_raw;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 一次性定时器首次触发即移除登记；重复定时器可多次触发；未知方法返回 false。
    #[test]
    fn dispatch_routes_timers_and_reports_unknown_methods() {
        // 使用高位测试专属 ID，避免与并行测试中 `NEXT_MOCK_TIMER_ID` 分配的低位 ID 冲突。
        const ONESHOT_ID: u64 = 900_001;
        const INTERVAL_ID: u64 = 900_002;
        let oneshot_fires = Arc::new(AtomicU64::new(0));
        let interval_fires = Arc::new(AtomicU64::new(0));

        let counter = oneshot_fires.clone();
        register_timer(
            ONESHOT_ID,
            false,
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let counter = interval_fires.clone();
        register_timer(
            INTERVAL_ID,
            true,
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );

        for _ in 0..2 {
            let r1 = to_raw(&TimerFiredParams { id: ONESHOT_ID }).unwrap();
            assert!(dispatch(event::TIMER_FIRED, Some(r1.as_ref())));
            let r2 = to_raw(&TimerFiredParams { id: INTERVAL_ID }).unwrap();
            assert!(dispatch(event::TIMER_FIRED, Some(r2.as_ref())));
        }

        assert_eq!(oneshot_fires.load(Ordering::SeqCst), 1);
        assert_eq!(interval_fires.load(Ordering::SeqCst), 2);
        // 一次性定时器登记已移除，重复定时器仍在。
        assert!(!TIMERS.contains_key(&ONESHOT_ID));
        assert!(TIMERS.contains_key(&INTERVAL_ID));
        // 坏回调 panic 被隔离：不传播出 dispatch，读循环继续服务。
        register_timer(INTERVAL_ID, true, Arc::new(|_| panic!("坏回调")));
        let r2 = to_raw(&TimerFiredParams { id: INTERVAL_ID }).unwrap();
        assert!(dispatch(event::TIMER_FIRED, Some(r2.as_ref())));
        assert_eq!(interval_fires.load(Ordering::SeqCst), 2);
        unregister_timer(INTERVAL_ID);
        assert!(!TIMERS.contains_key(&ONESHOT_ID));
        assert!(!TIMERS.contains_key(&INTERVAL_ID));

        assert!(!dispatch("plugin/unknown.method", None));
    }

    /// 订阅事件按插件内 ID 路由；未登记的 ID 不触发任何处理函数。
    #[test]
    fn dispatch_routes_subscriptions_by_id() {
        let hits = Arc::new(AtomicU64::new(0));
        let counter = hits.clone();
        register_installation(
            "sub-a".to_string(),
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let sub_a = to_raw(&InstallationEventParams {
            id: "sub-a".to_string(),
            event: InstallationEvent {
                changed_paths: vec!["C:/x/a.lnk".to_string()],
                kind: InstallationEventKind::Created,
            },
        })
        .unwrap();
        assert!(dispatch(event::INSTALLATION_EVENT, Some(sub_a.as_ref())));
        // 未登记 ID：方法被识别但无处理函数。
        let sub_b = to_raw(&InstallationEventParams {
            id: "sub-b".to_string(),
            event: InstallationEvent {
                changed_paths: Vec::new(),
                kind: InstallationEventKind::Other,
            },
        })
        .unwrap();
        assert!(dispatch(event::INSTALLATION_EVENT, Some(sub_b.as_ref())));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        unregister_installation("sub-a");
        assert!(!INSTALLATION_SUBS.contains_key("sub-a"));
    }

    /// 验证模型流有界通道溢出时自动注销流、关闭接收端并触发远端取消回调。
    #[test]
    fn model_stream_overflow_removes_stream_and_invokes_cancel_callback() {
        let (tx, mut rx) = mpsc::channel(MODEL_STREAM_BUFFER_CAPACITY);
        let cancel_hits = Arc::new(AtomicU64::new(0));
        let cancel_hits_cb = Arc::clone(&cancel_hits);
        let sid = "test-overflow-stream".to_string();

        register_model_stream(
            sid.clone(),
            tx,
            Arc::new(move || {
                cancel_hits_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        // 塞满 256 个槽位不消费，此时仍在线且未触发取消
        for i in 0..MODEL_STREAM_BUFFER_CAPACITY {
            let payload = to_raw(&ModelStreamChunkEvent {
                stream_id: sid.clone(),
                chunk: ModelStreamChunk::Delta(format!("c{i}")),
            })
            .unwrap();
            assert!(dispatch(event::MODEL_STREAM_CHUNK, Some(payload.as_ref())));
        }
        assert!(has_model_stream(&sid));
        assert_eq!(cancel_hits.load(Ordering::SeqCst), 0);

        // 第 257 条分片触发 TrySendError::Full -> 注销流并回调取消
        let overflow_payload = to_raw(&ModelStreamChunkEvent {
            stream_id: sid.clone(),
            chunk: ModelStreamChunk::Delta("overflow".into()),
        })
        .unwrap();
        assert!(dispatch(
            event::MODEL_STREAM_CHUNK,
            Some(overflow_payload.as_ref())
        ));
        assert!(!has_model_stream(&sid));
        assert_eq!(cancel_hits.load(Ordering::SeqCst), 1);

        // 消费完已缓冲的 256 条后通道自然关闭返回 Disconnected
        let mut received = 0usize;
        while rx.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, MODEL_STREAM_BUFFER_CAPACITY);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }
}
