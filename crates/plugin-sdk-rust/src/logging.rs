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

        tracing::subscriber::with_default(subscriber, || {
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
        tracing::subscriber::with_default(sub, || {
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
        tracing::subscriber::with_default(sub, || {
            tracing::debug!("d");
            tracing::info!("i");
        });
        assert_eq!(*recorded.lock().unwrap(), vec!["DEBUG", "INFO"]);
    }
}
