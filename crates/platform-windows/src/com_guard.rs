use std::marker::PhantomData;
use windows::Win32::System::Com::{CoInitialize, CoUninitialize};

/// COM 初始化守卫。以 STA 模式初始化 COM，析构时按需调用 `CoUninitialize`。
/// 自动处理 `RPC_E_CHANGED_MODE`（线程已用其他模式初始化 COM）— 此情况下 COM 仍可使用。
///
/// 仅限 `platform-windows` 及 Windows 宿主在单个线程作用域中短生命周期持有；
/// COM 套间与当前线程绑定，因此通过 `PhantomData<*const ()>` 在编译期禁止跨线程发送或共享（`!Send + !Sync`）。
pub struct ComGuard {
    /// 析构时是否需要调用 `CoUninitialize` 平衡本守卫建立的引用计数。
    should_uninit: bool,
    /// 编译期约束标记（`!Send + !Sync`），确保 `CoInitialize` 与 `CoUninitialize` 在同一线程配对调用。
    _not_send_sync: PhantomData<*const ()>,
}

impl ComGuard {
    /// 以 STA 模式初始化当前线程的 COM。
    /// 成功时析构阶段会调用 `CoUninitialize` 平衡引用计数。
    /// 若 COM 已用其他模式初始化（`RPC_E_CHANGED_MODE`），不报错也不做清理。
    /// 参数：无。
    /// 返回：管理当前线程 COM 生命周期的守卫实例。
    ///
    /// # Safety
    /// 必须在调用 COM API 的线程上调用。
    pub unsafe fn init() -> Self {
        const RPC_E_CHANGED_MODE: i32 = -2147417850; // 0x80010106
        // SAFETY: 调用方保证在目标线程初始化 COM，成功时由 Drop 配对调用 CoUninitialize。
        let hr = unsafe { CoInitialize(None) };
        if hr.is_ok() {
            return Self {
                should_uninit: true,
                _not_send_sync: PhantomData,
            };
        }
        if hr.0 == RPC_E_CHANGED_MODE {
            return Self {
                should_uninit: false,
                _not_send_sync: PhantomData,
            };
        }
        tracing::warn!("COM 初始化失败：{:?}", hr);
        Self {
            should_uninit: false,
            _not_send_sync: PhantomData,
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ComGuard;

    /// 编译期验证 `ComGuard` 既非 `Send` 也非 `Sync`：
    /// 若 `ComGuard` 实现 `Send` 或 `Sync`，泛型参数推导会出现二义性从而触发编译错误。
    #[test]
    fn com_guard_is_not_send_and_not_sync() {
        trait NotSend<A> {
            fn check() {}
        }
        impl<T: ?Sized> NotSend<()> for T {}
        impl<T: Send + ?Sized> NotSend<u8> for T {}

        trait NotSync<A> {
            fn check() {}
        }
        impl<T: ?Sized> NotSync<()> for T {}
        impl<T: Sync + ?Sized> NotSync<u8> for T {}

        <ComGuard as NotSend<_>>::check();
        <ComGuard as NotSync<_>>::check();
    }
}
