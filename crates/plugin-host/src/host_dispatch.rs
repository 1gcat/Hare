//! HostDispatch — handles reverse (plugin→host) RPC calls.
//!
//! Routes host/* methods to the appropriate PluginHandle calls.

use hare_plugin_protocol::{JsonRpcError, RawValue, codes};

/// 宿主 → 插件的事件推送通道：把注册的回调经此通道以 JSON-RPC
/// 通知（`plugin/*` 命名空间，无 id）推送给插件进程。
#[async_trait::async_trait]
pub trait PluginEventSink: Send + Sync {
    /// 推送一条通知（fire-and-forget，失败仅记录日志；直接携带原始 JSON，避免双重 DOM）。
    /// 参数：method - `plugin/*` 推送方法名；params - 通知原始 JSON 载荷。
    fn notify(&self, method: &str, params: Option<Box<RawValue>>);

    /// 可靠异步推送一条事件（用于模型流式分片等不可丢失场景）：走独立有界背压队列与超时控制，
    /// 绝不与有损 `notify()` 混用；消费端卡死超时或传输关闭时返回错误，供上游中止流并释放配额。
    /// 参数：`method` - `plugin/*` 推送方法名；`params` - 通知原始 JSON 载荷。
    /// 返回：入队成功返回 `Ok(())`，背压超时或通道已关闭返回 `Err(String)`。
    async fn notify_reliable(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
    ) -> Result<(), String>;
}

/// Maps a host/* method name to the corresponding PluginHandle call.
/// The actual PluginHandle type is provided by crates/hare-core, so this is
/// a trait-based dispatch to avoid coupling plugin-host to crates/hare-core.
#[async_trait::async_trait]
pub trait HostCallHandler: Send + Sync {
    /// Handle a host/* RPC call. Returns `Ok(Option<Box<RawValue>>)` on success.
    async fn handle_host_call(
        &self,
        method: &str,
        params: Option<Box<RawValue>>,
    ) -> Result<Option<Box<RawValue>>, JsonRpcError>;

    /// 处理插件发来的单向通知（仅放行协议约定的通知型方法 `host/log` 与 `host/plugin.policy_changed`）。
    ///
    /// 非通知协议方法通过通知通道发送时记录告警并直接丢弃，不转发至 [`Self::handle_host_call`]，
    /// 防止插件借通知通道绕过请求并发控制并阻塞日志消费。
    async fn handle_host_notification(&self, method: &str, params: Option<Box<RawValue>>) {
        use hare_plugin_protocol::methods::{host as host_methods, notify as notify_methods};
        if method != host_methods::LOG && method != notify_methods::POLICY_CHANGED {
            tracing::warn!(
                method = %method,
                "拒绝非通知协议方法经通知通道调用"
            );
            return;
        }
        if let Err(e) = self.handle_host_call(method, params).await {
            tracing::debug!(method = %method, error = %e.message, "处理插件通知失败");
        }
    }

    /// 注入宿主 → 插件的事件推送通道（重启时重新注入，覆盖旧通道）。
    /// 默认空实现：不推送事件的宿主可忽略。
    fn attach_event_sink(&self, _sink: std::sync::Arc<dyn PluginEventSink>) {}

    /// 通知宿主推送通道已失效，注销该插件的订阅回调并取消其定时器。
    /// 默认空实现。
    async fn detach_event_sink(&self) {}

    /// 在持有插件操作锁准备拉起子进程前注册宿主句柄（默认空实现）。
    fn prepare_host_handle(&self) {}

    /// 在加载/重启失败、卸载或关停回收后注销宿主句柄（默认空实现）。
    fn release_host_handle(&self) {}

    /// 崩溃自动重启失败并在操作锁内完成子进程回滚与错误诊断记录后触发（默认空实现）。
    ///
    /// 参数：`_reason` - 重启或事务加载失败的诊断原因。
    fn on_restart_failed(&self, _reason: &str) {}
}

impl std::fmt::Debug for dyn HostCallHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HostCallHandler")
    }
}

/// Helper for creating "method not found" errors.
pub fn method_not_found(method: &str) -> JsonRpcError {
    JsonRpcError::new(
        codes::METHOD_NOT_FOUND,
        format!("host method not found: {}", method),
    )
}

/// Helper for creating "invalid params" errors.
pub fn invalid_params(msg: impl Into<String>) -> JsonRpcError {
    JsonRpcError::new(codes::INVALID_PARAMS, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_protocol::methods::{host as host_methods, notify as notify_methods};
    use std::sync::Mutex;

    struct RecordingHandler {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl HostCallHandler for RecordingHandler {
        async fn handle_host_call(
            &self,
            method: &str,
            _params: Option<Box<RawValue>>,
        ) -> Result<Option<Box<RawValue>>, JsonRpcError> {
            self.calls.lock().unwrap().push(method.to_string());
            Ok(None)
        }
    }

    #[tokio::test]
    async fn default_notification_handler_rejects_non_notification_methods() {
        let handler = RecordingHandler {
            calls: Mutex::new(Vec::new()),
        };

        handler
            .handle_host_notification(host_methods::MODEL_CHAT, None)
            .await;
        handler
            .handle_host_notification(host_methods::SHELL_OPEN, None)
            .await;
        assert!(handler.calls.lock().unwrap().is_empty());

        let log_raw = hare_plugin_protocol::to_raw(&serde_json::json!({})).unwrap();
        handler
            .handle_host_notification(host_methods::LOG, Some(log_raw))
            .await;
        handler
            .handle_host_notification(notify_methods::POLICY_CHANGED, None)
            .await;
        assert_eq!(
            *handler.calls.lock().unwrap(),
            vec![
                host_methods::LOG.to_string(),
                notify_methods::POLICY_CHANGED.to_string(),
            ]
        );
    }
}
