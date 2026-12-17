//! GPUI 搜索窗的平台窗口适配。

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;

pub use imp::*;
