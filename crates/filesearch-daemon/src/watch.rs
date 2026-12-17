// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 进程级卷索引变更广播与脏变更计数追踪器。
//!
//! 为 `volume_state` 提供无锁感知的通知通道，并为后台异步快照持久化
//! 与关机落盘预算判定提供唤醒与通知挂钩。

use std::sync::LazyLock;

#[cfg(test)]
use tokio::sync::watch;

/// 进程级单调递增变更序号广播源。
#[cfg(test)]
static CHANGES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

/// 进程级后台快照工作线程唤醒信号（用于首次全量构建完成或停机时即时唤醒）。
static SNAPSHOT_WAKE: LazyLock<(parking_lot::Mutex<u64>, parking_lot::Condvar)> =
    LazyLock::new(|| (parking_lot::Mutex::new(0), parking_lot::Condvar::new()));

/// 订阅进程内卷索引或卷集合的结构性/增量变更通知。
///
/// 返回：可异步等待新变更序号的 `watch::Receiver<u64>`。
#[cfg(test)]
pub(crate) fn subscribe_changes() -> watch::Receiver<u64> {
    CHANGES.subscribe()
}

/// 向所有内部观察者广播一次卷状态或索引代数的推进。
#[cfg(test)]
pub(crate) fn announce_change() {
    CHANGES.send_modify(|seq| *seq = seq.wrapping_add(1));
}

/// 唤醒后台快照持久化线程，使其立即检查待落盘的基线或停机任务。
pub(crate) fn wake_snapshot_worker() {
    let (lock, cv) = &*SNAPSHOT_WAKE;
    let mut seq = lock.lock();
    *seq = seq.wrapping_add(1);
    cv.notify_all();
}

/// 阻塞等待后台快照唤醒信号或直到超时 `timeout` 到期，并更新调用方持有的观测序号。
pub(crate) fn wait_snapshot_wake(last_seq: &mut u64, timeout: std::time::Duration) {
    let (lock, cv) = &*SNAPSHOT_WAKE;
    let mut seq = lock.lock();
    if *seq == *last_seq {
        cv.wait_for(&mut seq, timeout);
    }
    *last_seq = *seq;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn announce_change_notifies_active_subscribers() {
        let mut rx = subscribe_changes();
        let before = *rx.borrow_and_update();
        announce_change();
        rx.changed().await.expect("sender is LazyLock static");
        let after = *rx.borrow();
        assert_ne!(before, after);
    }
}
