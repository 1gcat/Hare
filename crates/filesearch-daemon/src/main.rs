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
use filesearch_core::init_global_rayon_pool;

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

/// 计算 `hare-fs-daemon` 进程级全局 Rayon 线程池的线程数上限（限制在 `2..=4`）。
///
/// 参数：
/// - `avail`：当前环境可用逻辑核心数。
///
/// 返回：封顶后的线程数（`avail.clamp(2, 4)`）。
#[cfg(any(windows, test))]
fn daemon_global_rayon_threads(avail: usize) -> usize {
    avail.clamp(2, 4)
}

/// 守护进程可执行文件主入口，在 Windows 下先行封顶全局 Rayon 线程池再将控制权移交 [`cli::run`]。
fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let avail = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(2);
        init_global_rayon_pool(daemon_global_rayon_threads(avail));
    }
    cli::run()
}

#[cfg(test)]
mod tests {
    use super::daemon_global_rayon_threads;

    /// 验证 `daemon_global_rayon_threads` 将不同逻辑核心数封顶在 `2..=4`。
    #[test]
    fn daemon_global_rayon_threads_clamps_logical_cores() {
        let cases = [(1, 2), (2, 2), (4, 4), (8, 4), (16, 4), (32, 4)];
        for (cores, expected) in cases {
            assert_eq!(
                daemon_global_rayon_threads(cores),
                expected,
                "cores={cores}"
            );
        }
    }
}
