//! Hare 后端库：配置、插件、搜索会话、CLI 服务与平台装配。
//!
//! 窗口、托盘与输入链路由 `hare-gpui` 外壳承载；本 crate 不依赖任何 UI 框架。

pub mod builtin_plugin;
pub mod cli_server;
pub mod core;
pub mod kernel;
pub mod logging;
pub mod plugin_framework;
pub mod plugin_market;
pub mod runtime;
pub mod sdk;
pub mod state;
pub mod updater;
pub mod utils;
pub mod window;

/// 幂等安装进程级 `rustls` 默认 `ring` 加密后端（重复调用安全）。
///
/// 参数：无。
/// 返回：无。若进程内已安装过默认 `CryptoProvider`，则静默忽略重复安装错误。
pub fn ensure_rustls_ring_provider() {
    // 统一选用纯 Rust ring 后端以避免引入 aws-lc-sys（CMake/NASM），此处忽略 rustls 对无后量子支持的弃用提示。
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}
