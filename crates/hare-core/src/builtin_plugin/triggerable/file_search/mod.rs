//! 内置极速文件检索行内插件（`file-search`，触发词 `f`）。
//!
//! 职责边界：
//! - 优先接入 Windows 特权 NTFS 守护进程 `hare-fs-daemon.exe`（Fail-Closed 命名管道校验 + v1 协议）；
//! - 守护进程不可用时按需启用 [`backend::LocalFallbackEngine`]（基于 `filesearch-local` 的本地目录索引与实时监听）；
//! - 对外经 [`plugin::FileSearchPlugin`] 通过 `inventory::submit!` 自动注册为内置行内插件，融合拼音匹配与 Frecency 排序。

pub mod backend;
pub mod icon;
pub mod plugin;
pub mod ranking;
pub mod service_ops;

pub use plugin::{
    FILE_SEARCH_PLUGIN_ID, FILE_SEARCH_TARGET_STATUS, FILE_SEARCH_TARGET_SYNTAX,
    FILE_SEARCH_TARGET_WARNING, FileSearchPlugin,
};
