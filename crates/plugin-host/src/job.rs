//! OS 级进程树生命周期兜底封装。
//!
//! - Windows：创建配置了 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job Object，
//!   并在子进程 spawn 后立即绑定；当句柄关闭或显式 `terminate()` 时，内核自动
//!   级联终止子进程及其全部孙进程。嵌套 Job 受限时仅告警降级，不阻断插件启动。
//! - Unix：记录在 `pre_exec` 中通过 `setsid()` 独立进程组的子进程 PGID，
//!   在 `terminate()` 或析构时向 `-pgid` 发送 `SIGKILL` 回收整棵进程树。

#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use tracing::warn;

/// OS 级进程树控制句柄，确保插件子进程及其派生孙进程在宿主退出或卸载时被干净回收。
pub struct ProcessJob {
    #[cfg(windows)]
    handle: OwnedHandle,
    /// 记录是否至少成功绑定过一个子进程，避免空 Job Object 误报 `terminate() == true`。
    #[cfg(windows)]
    assigned: AtomicBool,
    #[cfg(unix)]
    pgids: parking_lot::Mutex<Vec<libc::pid_t>>,
}

impl ProcessJob {
    /// 创建一个新的进程树控制句柄。
    ///
    /// 返回：创建与配置成功返回 `Some(ProcessJob)`；系统受限失败时记告警并返回 `None`（降级运行）。
    pub fn new() -> Option<Self> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };

            // SAFETY: CreateJobObjectW 传入空指针创建匿名 Job Object；失败时返回 NULL。
            let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if raw.is_null() {
                warn!(
                    error = %std::io::Error::last_os_error(),
                    "CreateJobObjectW 失败，降级为无 Job Object 运行"
                );
                return None;
            }
            // SAFETY: raw 是刚刚创建的有效 Job Object 句柄，所有权唯一移交给 OwnedHandle（Drop 自动 CloseHandle）。
            let handle = unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) };

            // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION 是纯 POD C 结构体，全零初始化安全。
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: handle 为有效 Job Object；info 指针与尺寸与 Win32 API 要求完全一致。
            let ok = unsafe {
                SetInformationJobObject(
                    handle.as_raw_handle() as HANDLE,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                warn!(
                    error = %std::io::Error::last_os_error(),
                    "SetInformationJobObject(KILL_ON_JOB_CLOSE) 失败，降级为无 Job Object 运行"
                );
                return None;
            }
            Some(Self {
                handle,
                assigned: AtomicBool::new(false),
            })
        }

        #[cfg(unix)]
        {
            Some(Self {
                pgids: parking_lot::Mutex::new(Vec::new()),
            })
        }

        #[cfg(not(any(windows, unix)))]
        {
            None
        }
    }

    /// 将刚启动的子进程绑定到当前进程树控制句柄。
    ///
    /// 参数：`child` - 刚完成 `spawn()` 的 Tokio 子进程句柄。
    /// 若在不支持嵌套 Job 的受限环境中失败，仅记录 `warn!` 降级，不阻断启动。
    pub fn assign_child(&self, child: &tokio::process::Child) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

            let Some(raw_proc) = child.raw_handle() else {
                warn!(pid = child.id(), "子进程句柄已不可用，跳过 Job Object 绑定");
                return;
            };
            // SAFETY: self.handle 与 raw_proc 分别为有效 Job Object 与子进程句柄。
            let ok = unsafe {
                AssignProcessToJobObject(self.handle.as_raw_handle() as HANDLE, raw_proc as HANDLE)
            };
            if ok == 0 {
                warn!(
                    pid = child.id(),
                    error = %std::io::Error::last_os_error(),
                    "AssignProcessToJobObject 失败（可能处于禁用嵌套 Job 的受限环境），降级运行"
                );
            } else {
                self.assigned.store(true, Ordering::Release);
            }
        }

        #[cfg(unix)]
        {
            if let Some(pid) = child.id()
                && let Ok(pgid) = libc::pid_t::try_from(pid)
                && pgid > 0
            {
                self.pgids.lock().push(pgid);
            }
        }

        #[cfg(not(any(windows, unix)))]
        {
            let _ = child;
        }
    }

    /// 在子进程已被 `wait()` 回收后解除其 PGID 登记，防止后续 `terminate()` 或 `Drop`
    /// 向可能已被操作系统复用的 PID/PGID 发送 `SIGKILL`（消除 Unix PID-reuse TOCTOU）。
    ///
    /// 参数：`pid` - 已完成回收的子进程 PID（Windows 下 Job Object 由内核句柄标识，为空操作）。
    pub(crate) fn disarm_reaped(&self, pid: u32) {
        #[cfg(unix)]
        {
            if let Ok(pgid) = libc::pid_t::try_from(pid) {
                self.pgids.lock().retain(|&p| p != pgid);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
        }
    }

    /// 显式终止绑定到本句柄的全部进程树（含子进程与派生孙进程）。
    ///
    /// 返回：`true` 表示已成功下发进程树终止指令；`false` 表示调用失败或未支持。
    pub(crate) fn terminate(&self) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;

            if !self.assigned.load(Ordering::Acquire) {
                return false;
            }
            // SAFETY: self.handle 为有效的 Job Object 句柄且至少有一个子进程已成功绑定。
            let ok = unsafe { TerminateJobObject(self.handle.as_raw_handle() as HANDLE, 1) };
            ok != 0
        }

        #[cfg(unix)]
        {
            let pgids: Vec<libc::pid_t> = self.pgids.lock().drain(..).collect();
            for pgid in &pgids {
                if *pgid > 0 {
                    // SAFETY: 仅在子进程刚退出或回收前（`pgids` 排空/`disarm_reaped` 之前）向独立进程组
                    // `-pgid` 发送 SIGKILL 回收子孙进程树，绝不向裸 `+pid` 发信号，且排空后不再复用该 PGID。
                    unsafe {
                        let _ = libc::kill(-(*pgid), libc::SIGKILL);
                    }
                }
            }
            !pgids.is_empty()
        }

        #[cfg(not(any(windows, unix)))]
        {
            false
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessJob {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

#[cfg(test)]
mod tests {
    use super::ProcessJob;

    /// 编译期守卫：`ProcessJob` 必须满足 `Send + Sync` 以安全跨异步任务持有。
    #[test]
    fn process_job_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ProcessJob>();
    }

    #[test]
    fn process_job_creates_successfully() {
        #[cfg(any(windows, unix))]
        assert!(ProcessJob::new().is_some(), "ProcessJob::new 应成功创建");
    }

    #[cfg(windows)]
    #[test]
    fn empty_process_job_terminate_returns_false_without_assignment() {
        let job = ProcessJob::new().expect("ProcessJob::new 应成功创建");
        assert!(
            !job.terminate(),
            "未成功绑定任何子进程的空 Job Object 调用 terminate() 必须返回 false 以触发回退强杀"
        );
        // Windows 下 disarm_reaped 为安全无副作用操作
        job.disarm_reaped(12345);
    }

    #[cfg(unix)]
    #[test]
    fn unix_disarm_reaped_prevents_terminate_from_signaling_reaped_pgid() {
        let job = ProcessJob::new().expect("ProcessJob::new 应成功创建");
        job.pgids.lock().push(999_999);
        job.disarm_reaped(999_999);
        assert!(
            !job.terminate(),
            "已回收 PID 经 disarm_reaped 移除后，terminate() 不得再发送任何信号"
        );
    }
}
