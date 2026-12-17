// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 跨线程取消阻塞同步 I/O（`CancelSynchronousIo`）模块。
//!
//! 用于 `filesearch-daemon` 监管器在关闭或卷卡死时唤醒阻塞在 `FSCTL_READ_USN_JOURNAL` / `open_volume` 中的工作线程。

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_NOT_FOUND, GetLastError, HANDLE,
};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetCurrentThreadId,
};

use crate::error::WinError;

/// 持有目标线程的真实复制句柄，供监管线程跨线程调用 `CancelSynchronousIo`；在 `Drop` 时自动关闭。
///
/// 供 `filesearch-daemon` 引导与 USN 追平线程及其监管器使用。
#[derive(Debug)]
pub struct ThreadIoHandle {
    /// 经 `DuplicateHandle` 复制的真实线程内核句柄（含 `THREAD_TERMINATE` 权限）。
    handle: HANDLE,
    /// 所属线程系统 ID，供日志诊断输出。
    pub thread_id: u32,
}

// SAFETY: 复制后的线程句柄无线程亲和性，专用于跨线程 `CancelSynchronousIo`。
unsafe impl Send for ThreadIoHandle {}
// SAFETY: 对同一句柄仅执行内核原子级 `CancelSynchronousIo` 与最终 `Drop` 时的 `CloseHandle`，支持并发共享引用。
unsafe impl Sync for ThreadIoHandle {}

impl Drop for ThreadIoHandle {
    fn drop(&mut self) {
        // SAFETY: `self.handle` 为本结构体独占的真实线程句柄，精确关闭一次。
        unsafe { CloseHandle(self.handle) };
    }
}

/// 复制当前调用线程的真实内核句柄，返回可跨线程传递的 [`ThreadIoHandle`]。
///
/// 必须在即将执行同步 I/O 的目标线程内部调用。失败时返回 [`WinError`]。
pub fn current_thread_io_handle() -> Result<ThreadIoHandle, WinError> {
    // SAFETY: `GetCurrentProcess` / `GetCurrentThread` 为有效伪句柄，`real` 为栈上输出参数。
    unsafe {
        let mut real: HANDLE = core::ptr::null_mut();
        let ok = DuplicateHandle(
            GetCurrentProcess(),
            GetCurrentThread(),
            GetCurrentProcess(),
            &mut real,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        );
        if ok == 0 {
            return Err(WinError {
                code: GetLastError(),
                context: "DuplicateHandle(GetCurrentThread)",
            });
        }
        Ok(ThreadIoHandle {
            handle: real,
            thread_id: GetCurrentThreadId(),
        })
    }
}

/// 取消 `thread` 当前正阻塞的同步 I/O。
///
/// 返回：`Ok(true)` 表示已成功取消（目标调用将收到 `ERROR_OPERATION_ABORTED`）；
/// `Ok(false)` 表示目标线程当前未处于可取消等待状态（`ERROR_NOT_FOUND`）；其余系统错误返回 `Err(WinError)`。
pub fn cancel_synchronous_io(thread: &ThreadIoHandle) -> Result<bool, WinError> {
    // SAFETY: `thread.handle` 为存活的真实线程句柄。
    unsafe {
        if CancelSynchronousIo(thread.handle) != 0 {
            return Ok(true);
        }
        let code = GetLastError();
        if code == ERROR_NOT_FOUND {
            return Ok(false);
        }
        Err(WinError {
            code,
            context: "CancelSynchronousIo",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn cancels_a_blocked_synchronous_read() {
        use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        use windows_sys::Win32::System::Pipes::CreatePipe;

        let mut read_end: HANDLE = core::ptr::null_mut();
        let mut write_end: HANDLE = core::ptr::null_mut();
        // SAFETY: 栈上输出参数有效，默认匿名管道参数。
        let ok = unsafe { CreatePipe(&mut read_end, &mut write_end, core::ptr::null(), 0) };
        assert_ne!(ok, 0, "CreatePipe failed");
        let read_end_addr = read_end as usize;

        let (tx, rx) = mpsc::channel();
        let blocked = std::thread::spawn(move || {
            let io = current_thread_io_handle().expect("duplicating own thread handle");
            tx.send(io).expect("send handle");
            let mut buf = [0u8; 16];
            let mut got: u32 = 0;
            // SAFETY: 对存活管道读端发起同步阻塞读。
            let ok = unsafe {
                ReadFile(
                    read_end_addr as HANDLE,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut got,
                    core::ptr::null_mut(),
                )
            };
            // SAFETY: `GetLastError` 无前置条件，第一时间获取失败原因。
            let err = unsafe { GetLastError() };
            (ok, err)
        });

        let io = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handle arrives");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match cancel_synchronous_io(&io) {
                Ok(true) => break,
                Ok(false) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "reader never entered a cancellable wait"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("CancelSynchronousIo errored: {e}"),
            }
        }

        let (ok, err) = blocked.join().expect("blocked thread joins");
        assert_eq!(ok, 0);
        assert_eq!(err, ERROR_OPERATION_ABORTED);

        // SAFETY: 关闭上面创建的两端管道句柄。
        unsafe {
            CloseHandle(read_end_addr as HANDLE);
            CloseHandle(write_end);
        }
    }
}
