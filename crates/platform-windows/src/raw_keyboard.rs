//! 全局键盘事件监听（Raw Input 输入汇聚）。
//!
//! 用 `RegisterRawInputDevices(RIDEV_INPUTSINK)` 把键盘原始输入**异步**投递到隐藏窗口：
//! 事件由系统输入线程投递，不拦截、不阻塞输入管线，也不会像 WH_KEYBOARD_LL 那样
//! 让系统等待回调返回（更不会因 `AttachThreadInput` 改动前台应用的键盘状态）。
//! 注册可随时注销，因此功能关闭后本进程不再读取任何全局输入。

use std::ffi::c_void;
use std::mem::{self, MaybeUninit};
use std::ptr;
use std::sync::mpsc::channel;
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RAWKEYBOARD, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW,
    GetWindowLongPtrW, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
    TranslateMessage, WM_CLOSE, WM_DESTROY, WM_INPUT, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

/// 通用桌面设备（键盘/鼠标）的 HID 用途页与用途 ID。
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
/// 键盘设备用途 ID。
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;
/// `RAWKEYBOARD::Flags` 的松开标志（winuser.h 的 RI_KEY_BREAK）。
const RI_KEY_BREAK: u16 = 0x01;

/// 一次全局键盘事件。
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawKeyEvent {
    /// 虚拟键码（如 0xA2 = 左 Ctrl）。
    pub vk: u16,
    /// true 表示按下，false 表示松开。
    pub is_down: bool,
}

/// 原始输入键盘监听器。
/// 内部持有隐藏窗口与注册在其上的 RIDEV_INPUTSINK 注册；`stop` 或 `Drop` 后监听线程退出、注册注销。
///
/// 仅限 `platform-windows` crate 内由 `WindowsHotkeyManager` 持有。
pub(crate) struct RawKeyboardListener {
    /// 隐藏窗口句柄。以 isize 保存使监听器可跨线程移动（HWND 为裸指针，不实现 Send）。
    hwnd: isize,
    /// 监听线程句柄；`None` 表示已触发停止并回收。
    thread: Option<JoinHandle<()>>,
}

impl RawKeyboardListener {
    /// 启动全局键盘监听。
    /// 参数：callback - 每个按键事件在监听线程内同步调用，需保持轻量（阻塞会拖住后续事件投递）。
    /// 返回：成功返回监听器；创建隐藏窗口或注册原始输入失败返回错误描述。
    pub(crate) fn start<F>(callback: F) -> Result<Self, String>
    where
        F: Fn(RawKeyEvent) + Send + 'static,
    {
        let (ready_tx, ready_rx) = channel::<Result<isize, String>>();
        let thread = thread::Builder::new()
            .name("hare-raw-keyboard".to_string())
            .spawn(move || {
                // 回调随线程栈存活；窗口的 GWLP_USERDATA 存其地址，窗口销毁后不再被调用
                let callback: Box<dyn Fn(RawKeyEvent) + Send> = Box::new(callback);
                let hmodule = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
                let hinstance = HINSTANCE(hmodule.0);
                let class_name = w!("HareRawKeyboardSink");
                let wnd_class = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_name,
                    ..Default::default()
                };
                // 类名固定、进程内只注册一次：重复启动时返回 0（类已存在），可忽略
                unsafe { RegisterClassW(&wnd_class) };

                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW,
                        class_name,
                        w!("HareRawKeyboardSink"),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(hinstance),
                        None,
                    )
                };
                let hwnd = match hwnd {
                    Ok(hwnd) => hwnd,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("创建原始输入隐藏窗口失败: {e}")));
                        return;
                    }
                };
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, &callback as *const _ as isize) };

                let registration = RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_KEYBOARD,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                };
                if let Err(e) = unsafe {
                    RegisterRawInputDevices(
                        &[registration],
                        std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                    )
                } {
                    let _ = ready_tx.send(Err(format!("注册原始输入键盘设备失败: {e}")));
                    let _ = unsafe { DestroyWindow(hwnd) };
                    return;
                }
                let _ = ready_tx.send(Ok(hwnd.0 as isize));

                let mut msg = MSG::default();
                unsafe {
                    // GetMessageW 出错时返回 -1（BOOL(-1).as_bool() 为 true），必须判断 > 0 避免死循环
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    // 窗口已在 WM_CLOSE 中销毁；这里注销注册做兜底
                    let unregister = RAWINPUTDEVICE {
                        usUsagePage: HID_USAGE_PAGE_GENERIC,
                        usUsage: HID_USAGE_GENERIC_KEYBOARD,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: HWND::default(),
                    };
                    let _ = RegisterRawInputDevices(
                        &[unregister],
                        std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                    );
                }
            })
            .map_err(|e| format!("创建原始输入监听线程失败: {e}"))?;

        let hwnd = ready_rx
            .recv()
            .map_err(|e| format!("原始输入监听线程未就绪: {e}"))??;
        Ok(Self {
            hwnd,
            thread: Some(thread),
        })
    }

    /// 停止监听的内部幂等收尾逻辑：向隐藏窗口投递 `WM_CLOSE` 并等待监听线程退出。
    /// 参数：无。
    /// 返回：无。重复调用为空操作，不会二次向已销毁窗口发消息。
    fn shutdown(&mut self) {
        if let Some(thread) = self.thread.take() {
            let hwnd = HWND(self.hwnd as *mut c_void);
            // SAFETY: hwnd 属于即将关闭的隐藏窗口，投递 WM_CLOSE 通知消息循环销毁窗口并退出。
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }

    /// 停止监听：请求监听线程退出消息循环并等待其收尾（销毁窗口、注销注册）。
    /// 返回：无。
    pub(crate) fn stop(mut self) {
        self.shutdown();
    }
}

impl Drop for RawKeyboardListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 隐藏窗口的消息处理：解析 WM_INPUT 键盘事件，其余交给默认处理。
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: 由 Win32 消息循环派发，hwnd/wparam/lparam 均来自系统窗口过程契约。
    match msg {
        WM_INPUT => unsafe {
            deliver_key_event(hwnd, lparam);
            // WM_INPUT 必须交回默认处理，系统才能完成原始输入缓冲清理
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 从 `GetRawInputData` 写入的对齐缓冲区安全解析键盘事件，避免构造越界 `&RAWINPUT` 引用。
///
/// 在 x64 下 `size_of::<RAWINPUT>()` 为 48 字节（因联合体含 `RAWMOUSE`），但键盘载荷仅 40 字节，
/// 直接解引用为 `&RAWINPUT` 属于 UB；此处严格校验实际写入字节数并经由裸指针读取对应字段。
/// 参数：`raw_ptr` - 满足 `RAWINPUT` 对齐、至少可读 `bytes_read` 字节的指针；
///       `bytes_read` - `GetRawInputData` 实际写入的字节数。
/// 返回：载荷为有效键盘事件时返回 `Some(RawKeyEvent)`；长度不足或非键盘类型返回 `None`。
unsafe fn parse_raw_keyboard_input(
    raw_ptr: *const RAWINPUT,
    bytes_read: usize,
) -> Option<RawKeyEvent> {
    let header_size = mem::size_of::<RAWINPUTHEADER>();
    if bytes_read < header_size {
        return None;
    }
    // SAFETY: bytes_read >= size_of::<RAWINPUTHEADER>()，header 位于偏移 0 且已由 GetRawInputData 写入。
    let header = unsafe { ptr::read(ptr::addr_of!((*raw_ptr).header)) };
    if header.dwType != RIM_TYPEKEYBOARD.0 {
        return None;
    }
    let keyboard_end = mem::offset_of!(RAWINPUT, data) + mem::size_of::<RAWKEYBOARD>();
    let min_keyboard_size = (header_size + mem::size_of::<RAWKEYBOARD>()).max(keyboard_end);
    if bytes_read < min_keyboard_size {
        return None;
    }
    // SAFETY: bytes_read 覆盖到 data.keyboard 末尾，且 header.dwType == RIM_TYPEKEYBOARD 确认 union 激活分支为 keyboard。
    let keyboard = unsafe { ptr::read(ptr::addr_of!((*raw_ptr).data.keyboard)) };
    Some(RawKeyEvent {
        vk: keyboard.VKey,
        is_down: keyboard.Flags & RI_KEY_BREAK == 0,
    })
}

/// 取出 WM_INPUT 载荷里的键盘事件并交给用户回调。
/// 参数：hwnd - 承载注册的隐藏窗口；lparam - WM_INPUT 的 lParam（HRAWINPUT）。
/// 返回：无。非键盘设备的消息直接忽略。
unsafe fn deliver_key_event(hwnd: HWND, lparam: LPARAM) {
    const {
        assert!(mem::align_of::<u64>() >= mem::align_of::<RAWINPUT>());
    }

    let handle = HRAWINPUT(lparam.0 as *mut c_void);
    let header_size = mem::size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0u32;
    // SAFETY: 首次调用传入 None 仅查询所需字节数。
    if unsafe { GetRawInputData(handle, RID_INPUT, None, &mut size, header_size) } == u32::MAX
        || size == 0
    {
        return;
    }

    let mut stack_buf = MaybeUninit::<RAWINPUT>::uninit();
    let mut heap_buf: Vec<u64>;
    let (buf_ptr, mut cb_size): (*mut c_void, u32) =
        if (size as usize) <= mem::size_of::<RAWINPUT>() {
            (stack_buf.as_mut_ptr() as *mut c_void, size)
        } else {
            let len_u64 = (size as usize).max(mem::size_of::<RAWINPUT>()).div_ceil(8);
            heap_buf = vec![0u64; len_u64];
            (heap_buf.as_mut_ptr() as *mut c_void, size)
        };

    // SAFETY: buf_ptr 按 RAWINPUT 对齐且至少可写 cb_size 字节，满足 GetRawInputData 写入前提。
    let read =
        unsafe { GetRawInputData(handle, RID_INPUT, Some(buf_ptr), &mut cb_size, header_size) };
    if read == u32::MAX || read == 0 {
        return;
    }

    // SAFETY: buf_ptr 指向有效且按 RAWINPUT 对齐的缓冲区，前 read 字节已由 GetRawInputData 初始化。
    let Some(event) =
        (unsafe { parse_raw_keyboard_input(buf_ptr as *const RAWINPUT, read as usize) })
    else {
        return;
    };

    // SAFETY: GWLP_USERDATA 指向本线程在窗口生命周期内持有的有效 Box 回调指针。
    let callback =
        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Box<dyn Fn(RawKeyEvent) + Send>;
    if !callback.is_null() {
        unsafe { (*callback)(event) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::RIM_TYPEMOUSE;

    /// 模拟 x64 下 GetRawInputData 返回的紧凑 40 字节键盘载荷（不含联合体尾部填充）。
    ///
    /// 仅限本测试模块用于验证 `parse_raw_keyboard_input` 不会越界读取 48 字节 `RAWINPUT`。
    #[repr(C)]
    struct CompactKeyboardRawInput {
        /// 原始输入头（24 字节 @ x64）。
        header: RAWINPUTHEADER,
        /// 键盘载荷（16 字节）。
        keyboard: RAWKEYBOARD,
    }

    /// 紧凑键盘缓冲区（尺寸小于 `size_of::<RAWINPUT>()`）应正确解码按下与松开事件。
    #[test]
    fn parse_raw_keyboard_input_accepts_compact_keyboard_payload() {
        let compact_size = mem::size_of::<CompactKeyboardRawInput>();
        assert!(
            compact_size <= mem::size_of::<RAWINPUT>(),
            "紧凑键盘载荷不应大于完整 RAWINPUT"
        );

        let down_payload = CompactKeyboardRawInput {
            header: RAWINPUTHEADER {
                dwType: RIM_TYPEKEYBOARD.0,
                dwSize: compact_size as u32,
                ..Default::default()
            },
            keyboard: RAWKEYBOARD {
                VKey: 0x11,
                Flags: 0,
                ..Default::default()
            },
        };
        let event = unsafe {
            parse_raw_keyboard_input((&raw const down_payload).cast::<RAWINPUT>(), compact_size)
        }
        .expect("有效按下载荷应成功解析");
        assert_eq!(event.vk, 0x11);
        assert!(event.is_down);

        let up_payload = CompactKeyboardRawInput {
            header: RAWINPUTHEADER {
                dwType: RIM_TYPEKEYBOARD.0,
                dwSize: compact_size as u32,
                ..Default::default()
            },
            keyboard: RAWKEYBOARD {
                VKey: 0xA2,
                Flags: RI_KEY_BREAK,
                ..Default::default()
            },
        };
        let event = unsafe {
            parse_raw_keyboard_input((&raw const up_payload).cast::<RAWINPUT>(), compact_size)
        }
        .expect("有效松开载荷应成功解析");
        assert_eq!(event.vk, 0xA2);
        assert!(!event.is_down);
    }

    /// 截断载荷与非键盘类型应安全返回 `None`，不得越界读取。
    #[test]
    fn parse_raw_keyboard_input_rejects_truncated_and_non_keyboard_payloads() {
        let compact_size = mem::size_of::<CompactKeyboardRawInput>();
        let header_size = mem::size_of::<RAWINPUTHEADER>();

        let payload = CompactKeyboardRawInput {
            header: RAWINPUTHEADER {
                dwType: RIM_TYPEKEYBOARD.0,
                dwSize: compact_size as u32,
                ..Default::default()
            },
            keyboard: RAWKEYBOARD {
                VKey: 0x11,
                Flags: 0,
                ..Default::default()
            },
        };
        let ptr = (&raw const payload).cast::<RAWINPUT>();

        unsafe {
            assert!(parse_raw_keyboard_input(ptr, 0).is_none());
            assert!(parse_raw_keyboard_input(ptr, header_size - 1).is_none());
            assert!(parse_raw_keyboard_input(ptr, header_size).is_none());
            assert!(parse_raw_keyboard_input(ptr, compact_size - 1).is_none());
        }

        let mouse_payload = CompactKeyboardRawInput {
            header: RAWINPUTHEADER {
                dwType: RIM_TYPEMOUSE.0,
                dwSize: header_size as u32,
                ..Default::default()
            },
            keyboard: RAWKEYBOARD::default(),
        };
        unsafe {
            assert!(
                parse_raw_keyboard_input(
                    (&raw const mouse_payload).cast::<RAWINPUT>(),
                    compact_size
                )
                .is_none()
            );
        }
    }

    /// `RawKeyboardListener` 支持经由 `Drop` 与显式 `stop()` 两种路径干净关闭并回收线程。
    #[test]
    fn raw_keyboard_listener_cleans_up_on_drop_and_stop() {
        let listener_for_drop = RawKeyboardListener::start(|_| {}).expect("启动原始输入监听失败");
        drop(listener_for_drop);

        let listener_for_stop =
            RawKeyboardListener::start(|_| {}).expect("再次启动原始输入监听失败");
        listener_for_stop.stop();
    }
}
