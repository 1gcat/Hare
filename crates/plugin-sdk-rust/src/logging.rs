//! 插件日志系统。
//!
//! 提供双写能力：
//! - 主干：`tracing` 事件 → stderr → 宿主收集到 `<log-dir>/<plugin-id>.log`（受 `EnvFilter` 控制，崩溃安全）
//! - 旁路：WARN/ERROR 事件 → 有界通道（容量 256，`try_send` 溢满丢弃）→ 后台任务 → `host/log` Notification（无双倍格式化）
//!
//! 插件开发者只需使用标准 `tracing::info!()` / `tracing::warn!()` / `tracing::error!()` 宏，
//! 无需调用 `host().log(...).await`。

use std::fmt::{self, Write as _};
use std::io;
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing_subscriber::EnvFilter;

/// 宿主日志旁路转发通道的有界容量，防止突发日志引发内存膨胀或反压。
pub const LOG_CHANNEL_CAPACITY: usize = 256;

/// 一条待转发到宿主的日志条目。
pub struct LogEntry {
    pub level: String,
    pub message: String,
}

/// 轻量收集单条 tracing 事件的 `message` 与结构化字段（避免经 `fmt::layer` 生成重复时间戳与级别）。
#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl MessageVisitor {
    fn push_field(&mut self, field: &Field, value: String) {
        if field.name() == "message" {
            self.message = Some(value);
        } else {
            self.fields.push(format!("{}={}", field.name(), value));
        }
    }

    fn finish(self) -> String {
        match (self.message, self.fields.is_empty()) {
            (Some(msg), true) => msg,
            (Some(msg), false) => format!("{msg} ({})", self.fields.join(", ")),
            (None, false) => self.fields.join(", "),
            (None, true) => String::new(),
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let mut buf = String::new();
        let _ = write!(buf, "{value:?}");
        self.push_field(field, buf);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.push_field(field, value.to_string());
    }
}

/// 将 WARN/ERROR 事件非阻塞投递到有界 `host/log` 转发通道的 `tracing_subscriber::Layer`。
pub(crate) struct HostForwardLayer {
    tx: mpsc::Sender<LogEntry>,
}

impl HostForwardLayer {
    pub(crate) fn new(tx: mpsc::Sender<LogEntry>) -> Self {
        Self { tx }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for HostForwardLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let level = match *event.metadata().level() {
            tracing::Level::WARN => "warn",
            tracing::Level::ERROR => "error",
            _ => return,
        };
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let message = visitor.finish();
        if !message.is_empty() {
            // 有界通道满时立即丢弃，不阻塞或反压调用者。
            let _ = self.tx.try_send(LogEntry {
                level: level.to_string(),
                message,
            });
        }
    }
}

/// 解析日志级别过滤器：优先 `HARE_PLUGIN_LOG`，其次 `RUST_LOG`，缺省 `info`。
pub(crate) fn parse_env_filter(hare_plugin_log: Option<&str>, rust_log: Option<&str>) -> EnvFilter {
    for candidate in [hare_plugin_log, rust_log].into_iter().flatten() {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            if let Ok(filter) = EnvFilter::try_new(trimmed) {
                return filter;
            }
        }
    }
    EnvFilter::new("info")
}

/// 初始化插件日志系统。
///
/// # 返回值
///
/// 返回有界 `mpsc::Receiver<LogEntry>`（容量 256），调用方需要 spawn 一个后台任务消费该通道，
/// 通过 `host/log` Notification 将 WARN/ERROR 日志转发到宿主。
///
/// # Panics
///
/// 如果全局 subscriber 已被设置（例如在测试中），`try_init()` 会静默忽略。
pub fn init_logging() -> mpsc::Receiver<LogEntry> {
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::Registry;

    let (log_tx, log_rx) = mpsc::channel::<LogEntry>(LOG_CHANNEL_CAPACITY);
    let env_filter = parse_env_filter(
        std::env::var("HARE_PLUGIN_LOG").ok().as_deref(),
        std::env::var("RUST_LOG").ok().as_deref(),
    );

    // 如果已设置（如嵌套测试），不重复初始化；stderr 关闭 ANSI 避免非终端产生转义乱码。
    let _ = Registry::default()
        .with(env_filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(io::stderr),
        )
        .with(HostForwardLayer::new(log_tx))
        .try_init();

    log_rx
}

/// 仅用于单元测试的静默占位 subscriber，仅限本文件测试辅助使用。
///
/// 始终返回 `Interest::never()` 且将 `max_level_hint()` 声明为 `LevelFilter::OFF`，
/// 用于常驻保持活跃 dispatcher 数量大于等于 2，防止 `tracing-core` 在并行单测中走
/// `Rebuilder::JustOne` 快路径并误用其他无 subscriber 线程的 `NoSubscriber` 覆盖
/// 共享 callsite 兴趣缓存。
#[cfg(test)]
struct DisabledSentinel;

#[cfg(test)]
impl tracing::Subscriber for DisabledSentinel {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        false
    }

    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::never()
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::OFF)
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {}

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// 确保进程内存在常驻 `OFF` 哨兵 dispatcher，使任意测试安装局部 subscriber 时
/// `tracing-core` 始终以多 dispatcher 路径重建 callsite 兴趣缓存。
///
/// 无入参、无返回值、不会失败。
#[cfg(test)]
fn ensure_multi_dispatcher() {
    static SENTINEL: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    let _ = SENTINEL.get_or_init(|| tracing::Dispatch::new(DisabledSentinel));
}

/// 在当前线程临时安装测试用 tracing subscriber 并执行同步闭包。
///
/// - 入参：`subscriber` 为本次测试要捕获日志/span 的 subscriber；`f` 为待执行同步闭包。
/// - 返回：透传闭包 `f` 的返回值，不会额外产生错误。
#[cfg(test)]
pub(crate) fn with_test_subscriber<T, S>(subscriber: S, f: impl FnOnce() -> T) -> T
where
    S: tracing::Subscriber + Send + Sync + 'static,
{
    ensure_multi_dispatcher();
    tracing::subscriber::with_default(subscriber, f)
}

/// 将测试用 tracing subscriber 绑定到异步 Future 的每次 poll 作用域。
///
/// - 入参：`subscriber` 为本次测试要捕获日志/span 的 subscriber；`fut` 为待执行异步任务。
/// - 返回：附带该 subscriber 作用域的 `WithDispatch<F>`，不会额外产生错误。
#[cfg(test)]
pub(crate) fn with_test_subscriber_async<F, S>(
    subscriber: S,
    fut: F,
) -> tracing::instrument::WithDispatch<F>
where
    F: std::future::Future,
    S: tracing::Subscriber + Send + Sync + 'static,
{
    use tracing::instrument::WithSubscriber as _;

    ensure_multi_dispatcher();
    fut.with_subscriber(subscriber)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::prelude::*;

    #[test]
    fn logging_uses_bounded_channel_env_filter_and_single_formatting() {
        let (tx, mut rx) = mpsc::channel::<LogEntry>(LOG_CHANNEL_CAPACITY);
        assert_eq!(LOG_CHANNEL_CAPACITY, 256);

        let layer = HostForwardLayer::new(tx);
        let subscriber = tracing_subscriber::Registry::default()
            .with(parse_env_filter(Some("warn"), Some("debug")))
            .with(layer);

        with_test_subscriber(subscriber, || {
            tracing::info!("ignored info");
            tracing::warn!("first warn");
            tracing::error!(code = 42, "boom error");
            for i in 0..300 {
                tracing::warn!("overflow #{i}");
            }
        });

        let mut drained = Vec::new();
        while let Ok(entry) = rx.try_recv() {
            drained.push(entry);
        }
        assert_eq!(
            drained.len(),
            256,
            "bounded channel(256) must retain 256 entries and drop overflow"
        );
        assert_eq!(drained[0].level, "warn");
        assert_eq!(drained[0].message, "first warn");
        assert_eq!(drained[1].level, "error");
        assert!(drained[1].message.contains("boom error"));
        assert!(drained[1].message.contains("code=42"));
        assert!(
            !drained[0].message.contains("WARN"),
            "must not double-format level/timestamp into host/log message: {:?}",
            drained[0].message
        );
    }

    #[test]
    fn env_filter_prefers_hare_plugin_log_then_rust_log_then_info() {
        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));

        struct CaptureLayer(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureLayer {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0
                    .lock()
                    .unwrap()
                    .push(event.metadata().level().to_string());
            }
        }

        // Default -> info
        let rec = Arc::clone(&recorded);
        let sub = tracing_subscriber::Registry::default()
            .with(parse_env_filter(None, None))
            .with(CaptureLayer(rec));
        with_test_subscriber(sub, || {
            tracing::debug!("d");
            tracing::info!("i");
        });
        assert_eq!(*recorded.lock().unwrap(), vec!["INFO"]);

        // HARE_PLUGIN_LOG overrides RUST_LOG
        recorded.lock().unwrap().clear();
        let rec = Arc::clone(&recorded);
        let sub = tracing_subscriber::Registry::default()
            .with(parse_env_filter(Some("debug"), Some("error")))
            .with(CaptureLayer(rec));
        with_test_subscriber(sub, || {
            tracing::debug!("d");
            tracing::info!("i");
        });
        assert_eq!(*recorded.lock().unwrap(), vec!["DEBUG", "INFO"]);
    }

    #[test]
    fn cross_thread_callsite_registration_does_not_disable_scoped_subscriber() {
        fn enter_probe_span() -> Option<&'static str> {
            let span = tracing::info_span!("cross_thread_callsite_probe");
            let _enter = span.enter();
            tracing::Span::current().metadata().map(|m| m.name())
        }

        let subscriber = tracing_subscriber::Registry::default();
        let observed = with_test_subscriber(subscriber, || {
            // 让无局部 subscriber 的后台线程率先注册共享 callsite，验证常驻哨兵可避免
            // tracing-core 将兴趣缓存误写为 Interest::never()。
            let bg = std::thread::spawn(enter_probe_span);
            let bg_seen = bg.join().expect("probe thread should not panic");
            assert_eq!(bg_seen, None);
            enter_probe_span()
        });
        assert_eq!(observed, Some("cross_thread_callsite_probe"));
    }
}
