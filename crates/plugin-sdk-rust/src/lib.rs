//! Hare Rust plugin SDK.
//!
//! Provides [`PluginApp`] / [`PluginAppBuilder`] and [`run()`] to wrap a plugin's
//! trait implementations in a JSON-RPC 2.0 stdio loop, handling LSP-style frame
//! transport, host API proxying, bounded tracing/log forwarding, and testing mocks.
//!
//! # Usage
//!
//! ```ignore
//! fn main() {
//!     hare_plugin_sdk_rust::run(MyPlugin::new())
//! }
//! ```

pub mod events;
pub mod host_proxy;
pub mod logging;
pub mod runtime;
pub mod trace;

use std::sync::OnceLock;

#[cfg(feature = "mock")]
pub use host_proxy::MockHostProxy;
pub use host_proxy::{HostError, HostProxy, HostTransport, ModelChatStream};
#[cfg(any(test, feature = "mock"))]
pub use runtime::with_host;
pub use runtime::{host, run, IntoShutdownHandler, PluginApp, PluginAppBuilder, RuntimeExitReason};
pub use trace::{instrument, span_for, with_trace};

/// 当前插件 id：`plugin/initialize` 握手时由宿主下发并写入，
/// 供 `t_key()` 自动补命名空间前缀。
static PLUGIN_ID: OnceLock<String> = OnceLock::new();

// 单元测试下每线程隔离的插件 ID 覆盖槽，避免 `OnceLock` 在并行测试间冲突。
#[cfg(any(test, feature = "mock"))]
thread_local! {
    static TEST_PLUGIN_ID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// 记录宿主下发的插件 id（SDK 运行时握手时调用，仅一次）。
pub(crate) fn set_plugin_id(plugin_id: &str) {
    let _ = PLUGIN_ID.set(plugin_id.to_string());
}

/// 读取当前已知插件 id（优先读取测试线程局域覆盖）。
pub(crate) fn current_plugin_id() -> Option<String> {
    #[cfg(any(test, feature = "mock"))]
    if let Some(id) = TEST_PLUGIN_ID.with(|slot| slot.borrow().clone()) {
        return Some(id);
    }
    PLUGIN_ID.get().cloned()
}

/// 在单元测试中为当前线程设置 `t_key()` 使用的插件 id（无全局状态冲突）。
/// 优先推荐使用 `PluginContext::t_key(&self, key)`，无须线程状态且跨异步任务天然隔离。
#[cfg(feature = "mock")]
pub fn set_plugin_id_for_test(plugin_id: &str) {
    set_test_plugin_id(plugin_id);
}

#[cfg(any(test, feature = "mock"))]
pub(crate) fn set_test_plugin_id(plugin_id: &str) {
    TEST_PLUGIN_ID.with(|slot| {
        *slot.borrow_mut() = Some(plugin_id.to_string());
    });
}

/// 从环境变量 `HARE_PLUGIN_ID` 预置插件 id，使 `t_key()` 可在组件构造
/// （`main()` 中、`run()` 之前）使用。宿主 spawn 插件时注入该变量；
/// 非宿主环境（本地调试等）可不调用，此时 `t_key()` 在握手前调用仍 panic。
pub fn init() {
    if let Ok(id) = std::env::var("HARE_PLUGIN_ID") {
        set_plugin_id(&id);
    }
}

/// 生成带当前插件命名空间前缀的翻译键（`plugin.<当前插件id>.<key>`）。
///
/// 插件 id 由 SDK 在 `plugin/initialize` 握手时自动注入，无需手动传入；
/// 配合插件目录 `i18n/<lang>.json` 语言包使用：宿主加载插件时读取该目录、
/// 统一加前缀合并进翻译目录，前端对 key-or-literal 文本（schema 标签、
/// 结果项动作 label 等）自动翻译；未提供语言包时原样显示 key 派生文本。
/// 若持有 `PluginContext`，亦可直接调用无全局状态的 `ctx.t_key(key)`。
///
/// # Panics
///
/// 在插件运行时初始化（`run()` 之后的握手或 `init()`）之前调用将 panic，
/// 因为此时尚不知道插件 id。
pub fn t_key(key: &str) -> String {
    let plugin_id = current_plugin_id().expect("t_key 必须在插件运行时初始化后调用（run() 之后）");
    format!("plugin.{plugin_id}.{key}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// t_key 自动补当前插件 id 前缀（测试线程局域隔离，不与并行运行时的 initialize 冲突）。
    #[test]
    fn t_key_prefixes_current_plugin_id() {
        set_test_plugin_id("com.example.hello-world");
        assert_eq!(t_key("greeting"), "plugin.com.example.hello-world.greeting");
        assert_eq!(t_key("sayHello"), "plugin.com.example.hello-world.sayHello");
    }
}
