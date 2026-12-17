//! Hare third-party plugin host.
//!
//! Manages subprocess lifecycle, JSON-RPC transport (LSP-style framed stdio),
//! bidirectional RPC client, and `RemoteComponent` implementations.

pub mod adapter;
pub mod circuit_breaker;
pub mod client;
pub mod host_dispatch;
pub mod icon;
pub mod installed;
pub mod job;
pub mod manager;
pub mod process;
pub mod transport;

pub use installed::InstalledPlugin;
