use crate::host::error::HostApiError;
use crate::services::timer::types::{TimerCallback, TimerId, TimerMode};
use async_trait::async_trait;
use std::time::Duration;

/// 定时器管理器 trait，定义平台无关的定时调度能力契约。
/// 支持一次性定时和重复定时的创建与取消。
/// 内部基于 tokio::sync::Notify（条件变量机制）实现触发。
#[async_trait]
pub trait TimerManager: Send + Sync {
    /// 预分配一个全局唯一的定时器 ID，供调用方在启动调度任务前注册归属关系。
    ///
    /// 参数：无。
    /// 返回：新分配的 TimerId。
    fn allocate_id(&self) -> TimerId;

    /// 使用预分配的 ID 创建定时器并启动后台调度任务。
    ///
    /// 参数：
    /// - id: 由 `allocate_id` 预分配的定时器 ID
    /// - delay: 延迟时长（OneShot 为触发延迟，Interval 为重复间隔）
    /// - mode: 定时模式（一次性或重复）
    /// - callback: 触发时调用的回调函数，接收 TimerId 作为参数
    ///
    /// 返回：成功返回 Ok(())；参数非法或创建失败返回 Err(HostApiError)。
    async fn set_timer_with_id(
        &self,
        id: TimerId,
        delay: Duration,
        mode: TimerMode,
        callback: TimerCallback,
    ) -> Result<(), HostApiError>;

    /// 创建一个定时器（分配 ID 并启动调度）。
    ///
    /// 参数：
    /// - delay: 延迟时长（OneShot 为触发延迟，Interval 为重复间隔）
    /// - mode: 定时模式（一次性或重复）
    /// - callback: 触发时调用的回调函数，接收 TimerId 作为参数
    ///
    /// 返回：TimerId，可用于后续取消定时器；参数非法或创建失败返回 Err(HostApiError)。
    async fn set_timer(
        &self,
        delay: Duration,
        mode: TimerMode,
        callback: TimerCallback,
    ) -> Result<TimerId, HostApiError> {
        let id = self.allocate_id();
        self.set_timer_with_id(id, delay, mode, callback).await?;
        Ok(id)
    }

    /// 取消指定 ID 的定时器。
    ///
    /// 参数：id - 要取消的定时器 ID。
    /// 返回：成功返回 Ok(())，定时器不存在时也返回 Ok(())。
    async fn cancel_timer(&self, id: TimerId) -> Result<(), HostApiError>;

    /// 取消所有定时器。
    async fn cancel_all(&self) -> Result<(), HostApiError>;
}
