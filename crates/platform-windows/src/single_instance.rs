//! Windows 单实例实现：命名互斥量 + 隐藏窗口 + WM_COPYDATA 通知。
//!
//! 首个实例创建互斥量与隐藏窗口；后续实例发现互斥量已存在时，
//! 向隐藏窗口发送工作目录与命令行参数，然后退出。

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CREATESTRUCTW, CreateWindowExW, DefWindowProcW, FindWindowW,
    GWL_STYLE, GWLP_USERDATA, GetWindowLongPtrW, GetWindowThreadProcessId, RegisterClassExW,
    SendMessageW, SetWindowLongPtrW, WM_COPYDATA, WM_CREATE, WM_DESTROY, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_OVERLAPPED, WS_POPUP,
    WS_VISIBLE,
};
use windows::core::PCWSTR;

/// WM_COPYDATA 的私有标识，区分本应用的单实例消息。
const SINGLE_INSTANCE_COPYDATA_MAGIC: usize = 0x5A4C;
/// 单实例 `WM_COPYDATA` 允许传输的最大字节数（1 MiB），防止恶意或异常消息触发大内存读取。
const MAX_COPYDATA_BYTES: usize = 1024 * 1024;

/// 第二实例通知回调 —— 首个实例收到后续实例的命令行参数与工作目录。
pub type SecondaryInstanceCallback = Arc<dyn Fn(Vec<String>, String) + Send + Sync>;

/// 单实例获取结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleInstanceStatus {
    /// 当前进程是首个实例，已创建接收通知的隐藏窗口。
    Primary,
    /// 已有实例在运行，通知已发送；调用方应退出。
    Secondary,
}

/// 单实例运行时数据 —— 挂在隐藏窗口的 GWLP_USERDATA 上，随窗口销毁释放。
struct SingleInstanceUserData {
    /// 第二实例通知回调。
    callback: SecondaryInstanceCallback,
}

/// 单实例通知载荷 —— 经 `WM_COPYDATA` 跨进程传输工作目录与命令行参数。
///
/// 仅限本文件内用于同版本单实例 IPC 的 JSON 编解码，避免分隔符（如 `|`）与路径/URL 冲突。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SingleInstancePayload {
    /// 第二实例的工作目录路径。
    #[serde(rename = "cwd", default)]
    cwd: String,
    /// 第二实例的完整命令行参数列表。
    #[serde(rename = "args", default)]
    args: Vec<String>,
}

/// 将工作目录与命令行参数编码为 JSON 字节流。
/// 参数：`cwd` - 工作目录；`args` - 命令行参数列表。
/// 返回：编码成功且未超过 `MAX_COPYDATA_BYTES` 时返回 `Some(Vec<u8>)`，否则返回 `None`。
fn encode_payload(cwd: String, args: Vec<String>) -> Option<Vec<u8>> {
    let payload = SingleInstancePayload { cwd, args };
    let bytes = serde_json::to_vec(&payload).ok()?;
    (bytes.len() <= MAX_COPYDATA_BYTES).then_some(bytes)
}

/// 从有界字节切片解析单实例通知载荷。
/// 参数：`bytes` - `COPYDATASTRUCT` 给出的有界字节切片。
/// 返回：校验通过且 JSON 解析成功返回 `Some(SingleInstancePayload)`，否则返回 `None`。
fn decode_payload(bytes: &[u8]) -> Option<SingleInstancePayload> {
    if bytes.is_empty() || bytes.len() > MAX_COPYDATA_BYTES {
        return None;
    }
    let valid_bytes = bytes.split(|&b| b == 0).next().unwrap_or(&[]);
    if valid_bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(valid_bytes);
    serde_json::from_str::<SingleInstancePayload>(&text).ok()
}

/// 尝试成为应用唯一实例。
/// 参数：app_id - 互斥量、窗口类与窗口名的前缀（通常用应用 identifier）；
///       callback - 首个实例收到后续实例通知时调用，参数为命令行参数与工作目录。
/// 返回：Primary 表示获得唯一实例；Secondary 表示已有实例在运行且已收到通知。
/// 首个实例的互斥量与隐藏窗口随进程存活，不显式释放。
pub fn acquire_single_instance(
    app_id: &str,
    callback: SecondaryInstanceCallback,
) -> SingleInstanceStatus {
    let class_name = wide(&format!("{app_id}-sic"));
    let window_name = wide(&format!("{app_id}-siw"));
    let mutex_name = wide(&format!("{app_id}-sim"));

    let mutex = unsafe {
        CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr())).expect("创建单实例互斥量失败")
    };

    // 互斥量已存在说明已有实例：通知它并返回 Secondary。
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let hwnd =
            unsafe { FindWindowW(PCWSTR(class_name.as_ptr()), PCWSTR(window_name.as_ptr())) }
                .unwrap_or_default();
        unsafe {
            let _ = CloseHandle(mutex);
        };
        if hwnd.is_invalid() {
            warn!("单实例互斥量已存在，但未找到通知窗口");
        } else {
            unsafe { notify_primary(hwnd) };
        }
        return SingleInstanceStatus::Secondary;
    }

    let userdata = Box::into_raw(Box::new(SingleInstanceUserData { callback }));
    unsafe {
        create_event_target_window(&class_name, &window_name, userdata)
            .expect("创建单实例通知窗口失败");
    }
    info!("单实例校验通过，已创建通知窗口");
    SingleInstanceStatus::Primary
}

/// 向首个实例的隐藏窗口发送当前进程的工作目录与命令行参数。
/// 参数：hwnd - 首个实例的隐藏窗口。
/// 返回：无；编码超限或发送失败时记录告警并忽略。
unsafe fn notify_primary(hwnd: HWND) {
    let mut primary_pid: u32 = 0;
    // SAFETY: hwnd 为已定位的首实例隐藏窗口，查询其 PID 并授予置前权限。
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut primary_pid));
        if primary_pid != 0 {
            let _ = AllowSetForegroundWindow(primary_pid);
        }
    }
    let cwd = std::env::current_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let args: Vec<String> = std::env::args().collect();
    let Some(bytes) = encode_payload(cwd, args) else {
        warn!("单实例通知载荷序列化失败或超出大小上限，跳过发送");
        return;
    };
    let Ok(cb_data) = u32::try_from(bytes.len()) else {
        warn!("单实例通知载荷长度超出 u32 范围，跳过发送");
        return;
    };
    let cds = COPYDATASTRUCT {
        dwData: SINGLE_INSTANCE_COPYDATA_MAGIC,
        cbData: cb_data,
        lpData: bytes.as_ptr() as *mut c_void,
    };
    // SAFETY: cds 与 bytes 在同步 SendMessageW 返回前保持存活。
    unsafe {
        SendMessageW(
            hwnd,
            WM_COPYDATA,
            Some(WPARAM(0)),
            Some(LPARAM(&cds as *const _ as isize)),
        );
    }
}

/// 创建接收 WM_COPYDATA 的隐藏窗口。
/// 参数：class_name / window_name - 宽字符类名与窗口名；userdata - 回调数据指针。
/// 返回：创建成功返回窗口句柄；注册或创建失败返回错误。
unsafe fn create_event_target_window(
    class_name: &[u16],
    window_name: &[u16],
    userdata: *mut SingleInstanceUserData,
) -> windows::core::Result<HWND> {
    // SAFETY: class_name/window_name 为 NUL 结尾 UTF-16 切片，userdata 由窗口过程接管并在 WM_DESTROY 释放。
    let module = unsafe { GetModuleHandleW(None) }?;
    let instance = HINSTANCE(module.0);
    let window_class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(single_instance_window_proc),
        hInstance: instance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe { RegisterClassExW(&window_class) };

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_name.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            Some(userdata as *const c_void),
        )
    }?;

    // 隐藏窗口需要可见样式才能参与部分消息分发，LAYERED 保证不显示。
    unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_VISIBLE | WS_POPUP).0 as isize) };
    Ok(hwnd)
}

/// 隐藏窗口过程：处理创建、WM_COPYDATA 与销毁。
/// 参数由 Win32 传入。
/// 返回：处理结果为 0/1；其余消息交给默认过程。
unsafe extern "system" fn single_instance_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            // SAFETY: Win32 保证 WM_CREATE 的 lparam 指向有效 CREATESTRUCTW，其中 lpCreateParams 为 userdata。
            unsafe {
                let create_struct = &*(lparam.0 as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, create_struct.lpCreateParams as isize);
            }
            LRESULT(0)
        }
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            // SAFETY: Win32 保证 WM_COPYDATA 的非空 lparam 指向有效 COPYDATASTRUCT。
            let copy_data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            if copy_data.dwData == SINGLE_INSTANCE_COPYDATA_MAGIC {
                let cb_data = copy_data.cbData as usize;
                if copy_data.lpData.is_null() || cb_data == 0 || cb_data > MAX_COPYDATA_BYTES {
                    warn!("收到非法或超限的 WM_COPYDATA 载荷（cbData={cb_data}），已忽略");
                    return LRESULT(0);
                }

                // SAFETY: GWLP_USERDATA 在 WM_DESTROY 清零前指向有效 SingleInstanceUserData；此处先判空再克隆回调 Arc。
                let userdata_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
                    as *const SingleInstanceUserData;
                if userdata_ptr.is_null() {
                    warn!("收到 WM_COPYDATA 时回调数据指针为空，已忽略");
                    return LRESULT(0);
                }

                // SAFETY: lpData 非空且 cb_data 在有界范围内，按实际长度构造切片避免越界扫描。
                let bytes =
                    unsafe { std::slice::from_raw_parts(copy_data.lpData as *const u8, cb_data) };
                if let Some(payload) = decode_payload(bytes) {
                    let callback = unsafe { Arc::clone(&(*userdata_ptr).callback) };
                    callback(payload.args, payload.cwd);
                } else {
                    warn!("单实例 WM_COPYDATA 载荷 JSON 解析失败，已忽略");
                }
            }
            LRESULT(1)
        }
        WM_DESTROY => {
            // SAFETY: WM_DESTROY 仅触发一次；先清零 GWLP_USERDATA 再释放 Box，避免后续消息解引用悬垂指针。
            unsafe {
                let userdata =
                    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SingleInstanceUserData;
                if !userdata.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(userdata));
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 把字符串编码为以 NUL 结尾的 UTF-16。
/// 参数：value - 待编码字符串。
/// 返回：包含结尾 NUL 的宽字符序列。
fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 含 `|`、空格、中文与深链接 URL 的工作目录与参数应经 JSON 完整往返无损解码。
    #[test]
    fn payload_round_trip_preserves_pipes_and_special_characters() {
        let cwd = r"C:\Users\野兔\dir|with|pipe\sub folder".to_string();
        let args = vec![
            r"C:\Program Files\Hare\hare.exe".to_string(),
            "hare://open?query=a|b|c&tag=1|2".to_string(),
            "arg with | pipe | and \"quotes\"".to_string(),
        ];

        let encoded = encode_payload(cwd.clone(), args.clone()).expect("编码应成功");
        let decoded = decode_payload(&encoded).expect("解码应成功");
        assert_eq!(decoded.cwd, cwd);
        assert_eq!(decoded.args, args);
    }

    /// 含结尾 NUL 字节及 NUL 后冗余数据的有界切片仅解析首个 NUL 之前的内容。
    #[test]
    fn decode_payload_stops_at_first_nul_byte() {
        let mut encoded = encode_payload(
            r"C:\work".to_string(),
            vec!["hare.exe".to_string(), "a|b".to_string()],
        )
        .expect("编码应成功");
        encoded.push(0);
        encoded.extend_from_slice(b"trailing garbage that is not json");

        let decoded = decode_payload(&encoded).expect("应在首个 NUL 截断并解析成功");
        assert_eq!(decoded.cwd, r"C:\work");
        assert_eq!(decoded.args, vec!["hare.exe", "a|b"]);
    }

    /// 空切片、超限切片、全 NUL 或非法 JSON 均应安全返回 `None`。
    #[test]
    fn decode_payload_rejects_empty_oversized_and_invalid_inputs() {
        assert!(decode_payload(&[]).is_none());
        assert!(decode_payload(&[0, 0, 0]).is_none());
        assert!(decode_payload(b"C:\\work|arg1|arg2").is_none());

        let oversized = vec![b' '; MAX_COPYDATA_BYTES + 1];
        assert!(decode_payload(&oversized).is_none());
    }
}
