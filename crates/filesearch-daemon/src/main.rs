// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! Hare 特权文件系统索引守护进程（`hare-fs-daemon.exe`）主入口。
//!
//! 负责全盘固定 NTFS 卷 MFT 引导、USN 变更日志实时追平与加固命名管道检索服务；
//! 独立运行于特权系统服务上下文，不直接链接进非特权 `Hare.exe` 主进程。

// 使用 mimalloc 线程本地小对象缓存 + 大块直返 OS 页分配器，避免 Windows 默认堆在高频路径查询与大索引构建期间产生锁竞争或内存驻留膨胀。
#[cfg(windows)]
#[global_allocator]
static GLOBAL: alloc::DaemonAlloc = alloc::DaemonAlloc;

#[cfg(windows)]
mod alloc;
#[cfg(windows)]
mod bootstrap;
mod cli;
#[cfg(windows)]
mod server;
#[cfg(windows)]
mod service;
#[cfg(any(windows, test))]
mod service_meta;
#[cfg(windows)]
mod supervisor;
#[cfg(windows)]
mod tail;
#[cfg(windows)]
mod volume_state;
#[cfg(windows)]
mod watch;

/// 守护进程可执行文件主入口，将控制权移交 [`cli::run`]。
fn main() -> anyhow::Result<()> {
    cli::run()
}
