//! 热路径插件超时熔断器。
//!
//! 职责：按组件 / 插件 ID 追踪连续超时次数，连续超时达到阈值后进入冷却期并短路后续热路径 RPC，
//! 防止持续超时的慢插件反复拖累搜索输入响应；冷却期满后放行单次探测，成功即恢复、再次超时继续冷却。
//!
//! 使用范围：`plugin-host`（远端 `SearchEngine` / `ScoreBooster` 热路径熔断）与
//! `hare-core`（`trigger_matcher` 与 `session_dispatcher` 触发器熔断）共享同一实现。

use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 默认连续超时熔断阈值（连续 3 次超时触发熔断）。
const DEFAULT_FAILURE_THRESHOLD: u32 = 3;

/// 默认熔断冷却时长（30 秒）。
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(30);

/// 单个插件/组件的熔断状态记录。
///
/// 仅限本文件 (`circuit_breaker.rs`) 内使用。
#[derive(Debug, Clone, Copy)]
struct CircuitState {
    /// 连续超时计数；任一次成功调用即清零。
    consecutive_timeouts: u32,
    /// 熔断冷却截止时间；`None` 表示闭合态，未超过截止时间时跳过 RPC。
    open_until: Option<Instant>,
}

/// 热路径熔断器 —— 按插件/组件 ID 隔离慢超时故障。
///
/// 使用范围：`RemoteComponent` 持有实例保护远端 `SearchEngine`/`ScoreBooster`，
/// `SessionDispatcher` 持有实例保护 `match_candidate` 与 `match_query`。
/// 内部使用 `parking_lot::Mutex<HashMap<...>>` 并发安全访问，不跨 `.await` 持锁。
pub struct TriggerCircuitBreaker {
    /// 各标识当前的熔断计数与冷却截止时刻。
    states: Mutex<HashMap<String, CircuitState>>,
    /// 触发熔断所需的连续超时次数。
    threshold: u32,
    /// 触发熔断后的冷却跳过时长。
    cooldown: Duration,
}

impl Default for TriggerCircuitBreaker {
    fn default() -> Self {
        Self::new()
    }
}

impl TriggerCircuitBreaker {
    /// 使用默认策略（连续 3 次超时 → 30 秒冷却）构造熔断器。
    pub fn new() -> Self {
        Self::with_config(DEFAULT_FAILURE_THRESHOLD, DEFAULT_COOLDOWN)
    }

    /// 使用自定义阈值与冷却时长构造熔断器（供单元测试注入短冷却）。
    ///
    /// 参数：`threshold` - 触发熔断的连续超时次数（至少为 1）；`cooldown` - 熔断冷却时长。
    pub fn with_config(threshold: u32, cooldown: Duration) -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
            threshold: threshold.max(1),
            cooldown,
        }
    }

    /// 判断指定插件/组件当前是否处于熔断冷却期（`true` 表示应跳过 RPC）。
    ///
    /// 参数：`plugin_id` - 插件或组件唯一标识。
    /// 返回：处于冷却期内返回 `true`，闭合或已过冷却期允许半开探测返回 `false`。
    pub fn is_open(&self, plugin_id: &str) -> bool {
        self.states
            .lock()
            .get(plugin_id)
            .and_then(|state| state.open_until)
            .is_some_and(|until| Instant::now() < until)
    }

    /// 记录指定插件/组件发生一次热路径超时；连续超时达到阈值时进入冷却期。
    ///
    /// 参数：`plugin_id` - 插件或组件唯一标识。
    pub fn record_timeout(&self, plugin_id: &str) {
        let mut states = self.states.lock();
        let entry = states.entry(plugin_id.to_string()).or_insert(CircuitState {
            consecutive_timeouts: 0,
            open_until: None,
        });
        entry.consecutive_timeouts = entry.consecutive_timeouts.saturating_add(1);
        if entry.consecutive_timeouts >= self.threshold {
            entry.open_until = Some(Instant::now() + self.cooldown);
        }
    }

    /// 记录指定插件/组件完成一次正常响应；立即清零连续超时计数并关闭熔断器。
    ///
    /// 参数：`plugin_id` - 插件或组件唯一标识。
    pub fn record_success(&self, plugin_id: &str) {
        self.states.lock().remove(plugin_id);
    }

    /// 重置指定插件/组件的熔断状态（用于插件注销/重载/重启恢复）。
    ///
    /// 参数：`plugin_id` - 插件或组件唯一标识。
    pub fn reset(&self, plugin_id: &str) {
        self.states.lock().remove(plugin_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips_after_threshold_and_resets_on_success() {
        let cb = TriggerCircuitBreaker::with_config(3, Duration::from_secs(30));
        assert!(!cb.is_open("p1"));
        cb.record_timeout("p1");
        cb.record_timeout("p1");
        assert!(!cb.is_open("p1"), "未达 3 次阈值不应熔断");

        cb.record_success("p1");
        cb.record_timeout("p1");
        cb.record_timeout("p1");
        assert!(!cb.is_open("p1"), "成功后连续超时计数应清零");

        cb.record_timeout("p1");
        assert!(cb.is_open("p1"), "连续 3 次超时后必须熔断");
        assert!(!cb.is_open("p2"), "不同插件状态应相互隔离");

        cb.record_success("p1");
        assert!(!cb.is_open("p1"), "成功响应后应立即恢复闭合");
    }

    #[test]
    fn cooldown_expiry_allows_half_open_probe_and_reopens_on_timeout() {
        let cb = TriggerCircuitBreaker::with_config(3, Duration::from_millis(25));
        for _ in 0..3 {
            cb.record_timeout("slow");
        }
        assert!(cb.is_open("slow"));

        std::thread::sleep(Duration::from_millis(35));
        assert!(!cb.is_open("slow"), "冷却期满应放行半开探测");

        // 探测再次超时：立即重新进入冷却
        cb.record_timeout("slow");
        assert!(cb.is_open("slow"), "半开探测再次超时应立即续期熔断");

        cb.reset("slow");
        assert!(!cb.is_open("slow"), "reset 应彻底清除熔断状态");
    }
}
