// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 卷设备热插拔/安全弹出通知监听模块（`CM_Register_Notification`）。

use core::ffi::c_void;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_MapCrToWin32Err, CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEQUERYREMOVE,
    CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED, CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE,
    CM_NOTIFY_ACTION_DEVICEREMOVEPENDING, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
    CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CM_Register_Notification, CM_Unregister_Notification,
    CR_SUCCESS, HCMNOTIFICATION,
};
use windows_sys::Win32::Foundation::{ERROR_GEN_FAILURE, ERROR_SUCCESS};

use crate::error::WinError;
use crate::volume::VolumeHandle;

/// Windows 设备移除生命周期通知事件（由 `DeviceNotification` 回调传递）。
///
/// 供 `filesearch-daemon` 卷监管器在设备请求弹出或强制拔出时及时释放卷句柄。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    /// 系统询问是否允许移除设备：持有人须在回调返回前释放句柄，否则安全弹出将被阻止。
    QueryRemove,
    /// 先前的移除请求被其他持有人拒绝或取消，设备继续保持可用。
    QueryRemoveFailed,
    /// 设备正在移除或已完成移除（包括热拔出）。
    Removed,
}

type Callback = Box<dyn Fn(DeviceEvent) + Send + Sync>;

/// 已注册的卷设备移除通知句柄；在 `Drop` 时注销通知并等待在途回调完成后释放上下文。
///
/// 严禁在回调内部 `Drop` 本结构体（`CM_Unregister_Notification` 会等待当前回调返回导致自锁）。
pub struct DeviceNotification {
    /// `CM_Register_Notification` 返回的通知注册句柄。
    handle: HCMNOTIFICATION,
    /// 堆分配的回调闭包指针，在注销返回后由 `Drop` 释放一次。
    callback: *mut Callback,
}

// SAFETY: 注册句柄可跨线程注销，内部回调已约束为 `Send + Sync`。
unsafe impl Send for DeviceNotification {}

impl DeviceNotification {
    /// 为 `volume` 所指向的底层设备注册热插拔与安全弹出通知。
    ///
    /// 参数：`volume` 为打开的卷句柄；`on_event` 为通知到达时的回调函数。
    /// 返回：[`DeviceNotification`] 守卫，销毁即注销；注册失败返回 [`WinError`]。
    pub fn register(
        volume: &VolumeHandle,
        on_event: impl Fn(DeviceEvent) + Send + Sync + 'static,
    ) -> Result<Self, WinError> {
        let callback: *mut Callback = Box::into_raw(Box::new(Box::new(on_event)));
        let mut filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
            ..Default::default()
        };
        filter.u.DeviceHandle.hTarget = volume.as_handle();
        let mut handle: HCMNOTIFICATION = core::ptr::null_mut();
        // SAFETY: `filter` 已完整初始化，`callback` 持续存活至 `Drop` 中注销返回之后，`handle` 为有效输出指针。
        let cr = unsafe {
            CM_Register_Notification(
                &filter,
                callback as *const c_void,
                Some(on_notify),
                &mut handle,
            )
        };
        if cr != CR_SUCCESS {
            // SAFETY: 注册失败后系统未保留 `callback`，此处为唯一所有者。
            drop(unsafe { Box::from_raw(callback) });
            // SAFETY: 将 `CONFIGRET` 状态码映射为 Win32 错误码。
            let code = unsafe { CM_MapCrToWin32Err(cr, ERROR_GEN_FAILURE) };
            return Err(WinError {
                code,
                context: "CM_Register_Notification",
            });
        }
        Ok(Self { handle, callback })
    }
}

impl Drop for DeviceNotification {
    fn drop(&mut self) {
        // SAFETY: `self.handle` 由本结构体成功注册并只在此注销一次；注销返回后无在途回调，可安全释放 `self.callback`。
        unsafe {
            CM_Unregister_Notification(self.handle);
            drop(Box::from_raw(self.callback));
        }
    }
}

/// 系统线程池设备通知回调入口，吞并 panic 防止跨 FFI 边界展开。
unsafe extern "system" fn on_notify(
    _notification: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    let event = match action {
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE => DeviceEvent::QueryRemove,
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED => DeviceEvent::QueryRemoveFailed,
        CM_NOTIFY_ACTION_DEVICEREMOVEPENDING | CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE => {
            DeviceEvent::Removed
        }
        _ => return ERROR_SUCCESS,
    };
    // SAFETY: `context` 指向 `DeviceNotification::register` 堆分配的回调，在注销完成前持续有效。
    let callback = unsafe { &*(context as *const Callback) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(event)));
    ERROR_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_on_a_handle_and_unregisters_on_drop() {
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let handle = VolumeHandle::from_file(file);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let notification = DeviceNotification::register(&handle, move |_| {
            counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })
        .expect("registering on a file handle");
        drop(notification);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
