use async_trait::async_trait;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::window::WindowManager;
use std::time::Duration;
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, FALSE, HWND, LPARAM, POINT, RECT, TRUE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, GetClassNameW, GetForegroundWindow, GetParent,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    PostMessageW, SwitchToThisWindow, WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WindowFromPoint,
};
use windows::core::GUID;
use windows_core::BOOL;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};

/// Windows 平台窗口管理器实现。
/// 通过 Win32 API 实现进程遍历、窗口枚举与窗口激活。
pub struct WindowsWindowManager;

impl Default for WindowsWindowManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsWindowManager {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl WindowManager for WindowsWindowManager {
    /// 根据进程名激活已存在的窗口。
    /// 先尝试可见窗口；未找到时尝试目标进程的 Electron 托盘默认动作。
    async fn activate_window_by_process(&self, process_name: &str) -> Result<bool, HostApiError> {
        let name = process_name.to_string();
        let activated = tokio::task::spawn_blocking(move || {
            if let Some(hwnd) = get_window_by_process_name(&name) {
                unsafe {
                    SwitchToThisWindow(hwnd, true);
                }
                true
            } else {
                false
            }
        })
        .await
        .map_err(|e| HostApiError::WindowOperationFailed {
            detail: format!("窗口激活任务异常终止: {e}"),
        })?;
        if activated {
            Ok(true)
        } else {
            Ok(activate_electron_tray_by_process(process_name).await)
        }
    }
    /// 根据进程 PID 激活已存在的窗口。
    /// 枚举窗口匹配 GetWindowThreadProcessId 的可见窗口，调用 SwitchToThisWindow 激活。
    async fn activate_window_by_pid(&self, pid: u32) -> Result<bool, HostApiError> {
        tokio::task::spawn_blocking(move || {
            if let Some(hwnd) = get_window_by_pid(pid) {
                unsafe {
                    SwitchToThisWindow(hwnd, true);
                }
                true
            } else {
                false
            }
        })
        .await
        .map_err(|e| HostApiError::WindowOperationFailed {
            detail: format!("窗口激活任务异常终止: {e}"),
        })
    }

    /// 根据窗口标题的部分内容激活已存在的窗口。
    /// 枚举所有可见窗口，标题匹配后调用 SwitchToThisWindow 激活。
    async fn activate_window_by_title(&self, title: &str) -> Result<bool, HostApiError> {
        let title_owned = title.to_string();
        tokio::task::spawn_blocking(move || {
            if let Some(hwnd) = get_window_by_title(&title_owned) {
                unsafe {
                    SwitchToThisWindow(hwnd, true);
                }
                true
            } else {
                false
            }
        })
        .await
        .map_err(|e| HostApiError::WindowOperationFailed {
            detail: format!("窗口激活任务异常终止: {e}"),
        })
    }

    /// 检测当前前台窗口是否处于全屏状态。
    /// 参数：无。
    /// 返回：前台窗口与显示器左下角顶层窗口一致且尺寸覆盖显示器时返回 `true`。
    fn is_foreground_fullscreen(&self) -> bool {
        is_foreground_fullscreen_impl()
    }
}

/// 检测当前前台窗口是否处于全屏状态。
/// 参数：无。
/// 返回：前台窗口覆盖所在显示器区域时返回 `true`，无前台窗口或查询失败返回 `false`。
fn is_foreground_fullscreen_impl() -> bool {
    unsafe {
        let foreground_hwnd = GetForegroundWindow();
        if foreground_hwnd.0.is_null() {
            return false;
        }

        let monitor = MonitorFromWindow(foreground_hwnd, MONITOR_DEFAULTTOPRIMARY);
        let mut monitor_info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };

        if !GetMonitorInfoW(monitor, &mut monitor_info).as_bool() {
            return false;
        }

        let screen_rect = monitor_info.rcMonitor;
        let screen_width = screen_rect.right - screen_rect.left;
        let screen_height = screen_rect.bottom - screen_rect.top;

        let left_bottom_point = POINT {
            x: screen_rect.left,
            y: screen_rect.bottom - 1,
        };

        let left_bottom_hwnd = top_window_from_point(left_bottom_point);

        if foreground_hwnd.0 != left_bottom_hwnd.0 {
            return false;
        }

        let mut window_rect = RECT::default();
        if GetWindowRect(foreground_hwnd, &mut window_rect).is_err() {
            return false;
        }

        let window_width = window_rect.right - window_rect.left;
        let window_height = window_rect.bottom - window_rect.top;

        window_width >= screen_width && window_height >= screen_height
    }
}

/// 获取指定屏幕坐标点所属的顶层窗口句柄。
/// 参数：`point` - 屏幕物理像素坐标。
/// 返回：沿父链上溯到的顶层 `HWND`。
fn top_window_from_point(point: POINT) -> HWND {
    unsafe {
        let mut hwnd = WindowFromPoint(point);

        while let Ok(parent) = GetParent(hwnd) {
            if parent.0.is_null() {
                break;
            }
            hwnd = parent;
        }

        hwnd
    }
}

/// 托盘窗口枚举状态 —— 仅限本文件内使用。
///
/// 保存目标进程及其 Electron 托盘消息窗口句柄，供顶层窗口枚举回调写入。
struct ElectronTrayWindowData {
    /// 当前待查找托盘窗口所属进程 ID。
    process_id: u32,
    /// 找到时写入的托盘宿主窗口句柄；None 表示尚未找到。
    hwnd: Option<HWND>,
}

/// 查找指定进程的 Electron 托盘宿主窗口，仅限本文件内的窗口枚举使用。
unsafe extern "system" fn find_electron_tray_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: EnumWindows 同步回调期间 lparam 指向调用方栈上的 ElectronTrayWindowData。
    let data = unsafe { &mut *(lparam.0 as *mut ElectronTrayWindowData) };
    let mut process_id = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process_id)) };
    if process_id != data.process_id {
        return TRUE;
    }

    let mut class_name = [0u16; 64];
    let length = unsafe { GetClassNameW(hwnd, &mut class_name) };
    let class_name = String::from_utf16_lossy(&class_name[..length.max(0) as usize]);
    if class_name == "Electron_NotifyIconHostWindow" {
        data.hwnd = Some(hwnd);
        return FALSE;
    }
    TRUE
}

/// 根据进程名触发 QQ 当前 Electron 托盘图标默认动作。
/// 仅支持经验证的 QQ.exe/WM_APP+1 协议；图标记录经实时矩形验证后才发送回调。
async fn activate_electron_tray_by_process(process_name: &str) -> bool {
    let process_name = process_name.to_string();
    let Some(process_id) =
        tokio::task::spawn_blocking(move || trigger_electron_tray_sync(&process_name))
            .await
            .ok()
            .flatten()
    else {
        return false;
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    tokio::task::spawn_blocking(move || {
        let foreground = unsafe { GetForegroundWindow() };
        let mut foreground_process = 0;
        unsafe { GetWindowThreadProcessId(foreground, Some(&mut foreground_process)) };
        foreground_process == process_id
    })
    .await
    .unwrap_or(false)
}

/// 将 `PROCESSENTRY32W::szExeFile` 固定宽字符数组按首个 NUL 截断并转为小写。
///
/// `Process32NextW` 复用同一结构体时仅覆写到新进程名的 NUL 终止符，
/// 缓冲区后段可能残留上一条更长进程名的字符，必须在首个 `0u16` 处截断。
/// 参数：`buf` - 进程条目的 UTF-16 文件名缓冲区。
/// 返回：首个 NUL 之前内容转换后的小写字符串。
fn decode_process_exe_name(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).to_lowercase()
}

/// 同步扫描托盘图标记录与进程窗口并投递激活消息，供 `spawn_blocking` 调用。
fn trigger_electron_tray_sync(process_name: &str) -> Option<u32> {
    let target_name = std::path::Path::new(process_name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(process_name);
    if !target_name.eq_ignore_ascii_case("QQ.exe") {
        return None;
    }
    let target_name = target_name.to_lowercase();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let settings = hkcu
        .open_subkey_with_flags("Control Panel\\NotifyIconSettings", KEY_READ)
        .ok()?;

    let mut icon_ids = Vec::new();
    for subkey_name in settings.enum_keys().flatten() {
        let Ok(icon_key) = settings.open_subkey_with_flags(subkey_name, KEY_READ) else {
            continue;
        };
        let Ok(executable_path) = icon_key.get_value::<String, _>("ExecutablePath") else {
            continue;
        };
        let executable_name = std::path::Path::new(&executable_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if executable_name.eq_ignore_ascii_case(&target_name)
            && let Ok(icon_id) = icon_key.get_value::<u32, _>("UID")
        {
            icon_ids.push(icon_id);
        }
    }
    icon_ids.sort_unstable();
    icon_ids.dedup();
    if icon_ids.len() != 1 {
        return None;
    }

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut process = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut target_window = None;
    if unsafe { Process32FirstW(snapshot, &mut process) }.is_ok() {
        loop {
            let executable_name = decode_process_exe_name(&process.szExeFile);
            if executable_name == target_name {
                let mut data = ElectronTrayWindowData {
                    process_id: process.th32ProcessID,
                    hwnd: None,
                };
                unsafe {
                    let _ = EnumWindows(
                        Some(find_electron_tray_window),
                        LPARAM(&mut data as *mut _ as isize),
                    );
                }
                if let Some(hwnd) = data.hwnd {
                    target_window = Some((hwnd, data.process_id));
                    break;
                }
            }
            if unsafe { Process32NextW(snapshot, &mut process) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snapshot) };
    let (hwnd, process_id) = target_window?;

    let identifier = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: icon_ids[0],
        guidItem: GUID::zeroed(),
    };
    if unsafe { Shell_NotifyIconGetRect(&identifier) }.is_err() {
        return None;
    }
    if unsafe { AllowSetForegroundWindow(process_id) }.is_err() {
        return None;
    }

    let callback_message = WM_APP + 1;
    let posted = unsafe {
        PostMessageW(
            Some(hwnd),
            callback_message,
            WPARAM(icon_ids[0] as usize),
            LPARAM(WM_LBUTTONDOWN as isize),
        )
        .is_ok()
            && PostMessageW(
                Some(hwnd),
                callback_message,
                WPARAM(icon_ids[0] as usize),
                LPARAM(WM_LBUTTONUP as isize),
            )
            .is_ok()
    };
    posted.then_some(process_id)
}

/// 获取窗口标题
fn get_window_title(hwnd: HWND) -> String {
    unsafe {
        let length = GetWindowTextLengthW(hwnd);
        if length == 0 {
            return String::new();
        }

        let mut buffer = vec![0u16; length as usize + 1];
        let chars_copied = GetWindowTextW(hwnd, &mut buffer);
        if chars_copied == 0 {
            return String::new();
        }

        buffer.truncate(chars_copied as usize);
        String::from_utf16_lossy(&buffer)
    }
}

/// 用于窗口枚举的数据结构
struct WindowEnumData {
    process_id: u32,
    hwnd: Option<HWND>,
}

/// 窗口枚举回调函数，查找属于指定进程的可见窗口
unsafe extern "system" fn find_process_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: EnumWindows 同步回调期间 lparam 指向调用方栈上的 WindowEnumData。
    let data = unsafe { &mut *(lparam.0 as *mut WindowEnumData) };
    let mut pid: u32 = 0;

    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };

    if pid == data.process_id && unsafe { IsWindowVisible(hwnd) }.as_bool() {
        data.hwnd = Some(hwnd);
        return FALSE;
    }

    TRUE
}

/// 根据 exe 进程名获取目标窗口句柄。
fn get_window_by_process_name(process_name: &str) -> Option<HWND> {
    let mut result: Option<HWND> = None;

    unsafe {
        let snapshot = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(s) => s,
            Err(e) => {
                warn!("创建进程快照失败: {:?}", e);
                return None;
            }
        };

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let proc_name_lower = decode_process_exe_name(&entry.szExeFile);
                let process_name_lower = process_name.to_lowercase();
                if proc_name_lower == process_name_lower {
                    let process_id = entry.th32ProcessID;

                    let mut window_data = WindowEnumData {
                        process_id,
                        hwnd: None,
                    };

                    let _ = EnumWindows(
                        Some(find_process_window),
                        LPARAM(&mut window_data as *mut _ as isize),
                    );

                    if let Some(hwnd) = window_data.hwnd {
                        result = Some(hwnd);
                        break;
                    }
                }

                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }

        let _ = CloseHandle(snapshot);
    }
    result
}

/// 根据进程 PID 查找目标窗口句柄。
/// 枚举全部可见窗口，匹配 GetWindowThreadProcessId 属于该 pid 的窗口。
fn get_window_by_pid(pid: u32) -> Option<HWND> {
    let mut window_data = WindowEnumData {
        process_id: pid,
        hwnd: None,
    };

    unsafe {
        let _ = EnumWindows(
            Some(find_process_window),
            LPARAM(&mut window_data as *mut _ as isize),
        );
    }

    window_data.hwnd
}

/// 根据窗口标题的部分内容查找窗口句柄（不区分大小写）。
fn get_window_by_title(title_part: &str) -> Option<HWND> {
    let windows = get_all_windows();

    let matching_windows: Vec<_> = windows
        .iter()
        .filter(|(_, title)| {
            let title_part_lower = title_part.to_lowercase();
            let title_lower = title.to_lowercase();
            title_lower.contains(&title_part_lower)
        })
        .collect();

    if matching_windows.is_empty() {
        return None;
    }

    let (hwnd, _) = matching_windows[0];
    Some(*hwnd)
}

/// 枚举窗口的回调数据结构
struct EnumWindowsCallbackData {
    windows: Vec<(HWND, String)>,
}

/// 枚举窗口的回调函数
extern "system" fn get_all_windows_enum_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let data = &mut *(lparam.0 as *mut EnumWindowsCallbackData);

        if !IsWindowVisible(hwnd).as_bool() {
            return TRUE;
        }

        let title = get_window_title(hwnd);
        if !title.is_empty() {
            data.windows.push((hwnd, title));
        }

        TRUE
    }
}

/// 获取所有可见窗口及其标题
fn get_all_windows() -> Vec<(HWND, String)> {
    let mut data = EnumWindowsCallbackData {
        windows: Vec::new(),
    };

    unsafe {
        let _ = EnumWindows(
            Some(get_all_windows_enum_callback),
            LPARAM(&mut data as *mut _ as isize),
        );
    }

    data.windows
}

#[cfg(test)]
mod tests {
    use super::decode_process_exe_name;

    /// 复用 `PROCESSENTRY32W` 缓冲区导致 NUL 后残留旧进程名字符时，应只解码首个 NUL 之前的部分。
    #[test]
    fn decode_process_exe_name_stops_at_first_nul() {
        let dirty: Vec<u16> = "QQ.exe\0ndexer.exe\0\0".encode_utf16().collect();
        assert_eq!(decode_process_exe_name(&dirty), "qq.exe");

        let no_nul: Vec<u16> = "Code.EXE".encode_utf16().collect();
        assert_eq!(decode_process_exe_name(&no_nul), "code.exe");

        let leading_nul: Vec<u16> = "\0stale.exe".encode_utf16().collect();
        assert_eq!(decode_process_exe_name(&leading_nul), "");
    }
}
