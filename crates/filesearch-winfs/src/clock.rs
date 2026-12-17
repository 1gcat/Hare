// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 不受系统休眠/时钟回拨影响的单调唤醒时钟模块（`QueryUnbiasedInterruptTime`）。

use std::time::Duration;

use windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;

/// 返回系统自开机以来的累计活跃唤醒时长（排除休眠/睡眠阶段，不受系统时间修改影响）。
///
/// 精度约为系统时钟滴答（最大 15.625 ms），供 `filesearch-daemon` 存活心跳判断使用。
pub fn awake_time() -> Duration {
    let mut ticks: u64 = 0;
    // SAFETY: 写入栈上 `u64` 有效输出指针；该 API 仅在空指针时失败。
    unsafe { QueryUnbiasedInterruptTime(&mut ticks) };
    Duration::from_nanos(ticks.saturating_mul(100))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn awake_time_advances_with_time_awake() {
        let before = awake_time();
        std::thread::sleep(Duration::from_millis(250));
        let elapsed = awake_time() - before;
        assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }
}
