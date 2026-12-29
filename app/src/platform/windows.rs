//! GPUI 搜索窗的 Win32 适配。
//!
//! GPUI 只提供窗口内容与激活事件，不暴露显示/隐藏、置顶与跳过任务栏；
//! 这些启动器窗口语义在本模块集中实现，Host 与视图只调用这里的薄封装。

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use hare_plugin_api::services::window::MonitorInfo;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR,
    DWMWA_COLOR_NONE, DWMWA_NCRENDERING_POLICY, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmExtendFrameIntoClientArea,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleA, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    ReleaseCapture, SendInput, SetActiveWindow, SetFocus, VK_MENU,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, DestroyIcon, GUI_INMOVESIZE, GUITHREADINFO, GWL_EXSTYLE, GetCursorPos,
    GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, HICON, HWND_TOPMOST, ICON_BIG, ICON_SMALL, IMAGE_ICON, IsIconic,
    IsWindowVisible, LR_DEFAULTSIZE, LR_LOADFROMFILE, LoadImageW, PostMessageW, SC_MOVE, SM_CXICON,
    SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, WM_SETICON, WM_SYSCOMMAND, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST,
};
use windows::core::{BOOL, PCSTR, PCWSTR, w};

/// 进程级窗口图标句柄缓存（路径 → `(大图标 HICON, 小图标 HICON)`）。
///
/// Windows 任务栏与 DWM 在窗口存活期间随时按句柄读取图标，因此图标句柄需常驻进程生命周期，
/// 按路径缓存既避免重复加载泄漏 GDI 句柄，也确保句柄在窗口关闭前保持有效。
static WINDOW_ICON_CACHE: OnceLock<Mutex<HashMap<String, (isize, isize)>>> = OnceLock::new();

/// 从 GPUI 窗口读取顶层 HWND。
/// 参数：window - 当前 GPUI 窗口。
/// 返回：Windows 平台句柄；非 Windows 或读取失败返回 None。
pub fn window_hwnd(window: &gpui_kit::Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

/// 当前平台是否支持基于命中测试（`WindowControlArea::Drag` -> `HTCAPTION`）的原生拖动。
/// 参数：_window - 当前 GPUI 窗口。
/// 返回：Windows 平台始终返回 `true`。
pub fn supports_hit_test_drag(_window: &gpui_kit::Window) -> bool {
    true
}

/// 当前窗口是否需要客户端指针增量拖动（如 Linux X11 `override_redirect` 弹窗）。
/// 参数：_window - 当前 GPUI 窗口。
/// 返回：Windows 平台由 OS 负责拖拽，始终返回 `false`。
pub fn uses_client_drag(_window: &gpui_kit::Window) -> bool {
    false
}

/// 查询全局指针物理根坐标（Windows 走 OS 拖拽循环，无需客户端轮询）。
/// 返回：Windows 平台始终返回 `None`。
pub fn cursor_root_position() -> Option<(i32, i32)> {
    None
}

/// 异步触发 Windows 原生窗口拖动（释放鼠标捕获后投递 `WM_SYSCOMMAND(SC_MOVE | 0x0002)`）。
///
/// 严禁使用同步 `SendMessageW`，以免在 GPUI 事件分发借用期重入 `WndProc` 引发 `RefCell` panic。
/// 参数：window - 当前 GPUI 窗口。
/// 返回：无；窗口句柄无效时静默跳过。
pub fn start_window_move(window: &gpui_kit::Window) {
    let Some(hwnd) = window_hwnd(window).filter(|&h| h != 0) else {
        return;
    };
    unsafe {
        let _ = ReleaseCapture();
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut _)),
            WM_SYSCOMMAND,
            WPARAM(SC_MOVE as usize | 0x0002),
            LPARAM(0),
        );
    }
}

/// 查询指定 Windows 句柄当前是否正处于系统级移动或调整大小的模态循环（`GUI_INMOVESIZE`）。
/// 参数：hwnd - 顶层窗口句柄。
/// 返回：目标窗口正在执行系统模态移动/缩放时返回 `true`。
fn is_hwnd_in_move_size_loop(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let target = HWND(hwnd as *mut _);
    let thread_id = unsafe { GetWindowThreadProcessId(target, None) };
    if thread_id == 0 {
        return false;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(thread_id, &mut info) }.is_err() {
        return false;
    }
    info.flags.contains(GUI_INMOVESIZE) && info.hwndMoveSize == target
}

/// 查询当前窗口是否正处于系统级模态移动循环中。
/// 参数：window - 当前 GPUI 窗口。
/// 返回：Windows 返回 `Some(true/false)` 表示该窗口是否正处于 `GUI_INMOVESIZE` 模态拖动循环。
pub fn os_drag_active(window: &gpui_kit::Window) -> Option<bool> {
    let Some(hwnd) = window_hwnd(window).filter(|&h| h != 0) else {
        return Some(false);
    };
    Some(is_hwnd_in_move_size_loop(hwnd))
}

/// Windows 无 gpui-component Linux CSD 阴影外扩。
pub fn csd_outer_size(_window: &gpui_kit::Window, width: f32, height: f32) -> (f32, f32) {
    (width, height)
}

/// Windows 无 CSD 阴影外扩。
pub fn csd_outer_size_hint(_wayland_client_csd: bool, width: f32, height: f32) -> (f32, f32) {
    (width, height)
}

/// 当前平台窗口是否支持逐像素 Alpha 透明合成（供搜索窗圆角外廓裁决）。
/// 参数：_window - 当前 GPUI 窗口。
/// 返回：Windows 10/11 DirectComposition 常驻，始终返回 `true`。
pub fn supports_transparent_compositing(_window: &gpui_kit::Window) -> bool {
    true
}

/// 把窗口配置为启动器形态：置顶、跳过任务栏、关闭 DWM 矩形合成层/边框/阴影，
/// 仅由 DirectComposition 按 GPUI 圆角外廓做逐像素透明合成。
/// 参数：hwnd - 顶层窗口句柄。
/// 返回：无；Win32 调用失败只记录日志。
pub fn configure_launcher(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let window = HWND(hwnd as *mut _);
    unsafe {
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE);
        let style = style | WS_EX_TOPMOST.0 as isize | WS_EX_TOOLWINDOW.0 as isize;
        SetWindowLongPtrW(window, GWL_EXSTYLE, style);

        // 撤销 gpui-fast-windows 为 Transparent 设置的 ACCENT_ENABLE_TRANSPARENTGRADIENT，
        // 避免 Windows 11 在 DirectComposition 透明窗外围叠画矩形透明玻璃框。
        disable_window_composition_accent(window);

        // 彻底关闭 DWM 非客户区边框、默认圆角裁切与矩形阴影，确保四个圆角外部完全不可见。
        let ncrp = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_NCRENDERING_POLICY,
            (&ncrp as *const DWMNCRENDERINGPOLICY) as *const c_void,
            std::mem::size_of::<DWMNCRENDERINGPOLICY>() as u32,
        );
        let no_border = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_BORDER_COLOR,
            (&no_border as *const u32) as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let no_round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&no_round as *const DWM_WINDOW_CORNER_PREFERENCE) as *const c_void,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let zero_margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 0,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(window, &zero_margins);

        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// 关闭 `SetWindowCompositionAttribute` 的 `WCA_ACCENT_POLICY`（设为 `ACCENT_DISABLED = 0`）。
unsafe fn disable_window_composition_accent(hwnd: HWND) {
    #[repr(C)]
    struct AccentPolicy {
        accent_state: u32,
        accent_flags: u32,
        gradient_color: u32,
        animation_id: u32,
    }
    #[repr(C)]
    struct WindowCompositionAttribData {
        attrib: u32,
        pv_data: *mut c_void,
        cb_data: usize,
    }
    type SetWindowCompositionAttributeFn =
        unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL;

    // SAFETY: 动态解析 user32.dll 的 SetWindowCompositionAttribute 并传入有效栈结构体指针。
    let Ok(user32) = (unsafe { GetModuleHandleA(PCSTR::from_raw(c"user32.dll".as_ptr().cast())) })
    else {
        return;
    };
    let Some(proc) = (unsafe {
        GetProcAddress(
            user32,
            PCSTR::from_raw(c"SetWindowCompositionAttribute".as_ptr().cast()),
        )
    }) else {
        return;
    };
    let set_wca: SetWindowCompositionAttributeFn = unsafe { std::mem::transmute(proc) };
    let mut policy = AccentPolicy {
        accent_state: 0, // ACCENT_DISABLED
        accent_flags: 0,
        gradient_color: 0,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttribData {
        attrib: 19, // WCA_ACCENT_POLICY
        pv_data: (&mut policy as *mut AccentPolicy).cast(),
        cb_data: std::mem::size_of::<AccentPolicy>(),
    };
    let _ = unsafe { set_wca(hwnd, &mut data) };
}

/// Windows 10 1809 构建号下限（首次提供 `uxtheme.dll` 暗色模式序号接口）。
const WIN10_1809_BUILD: u32 = 17763;
/// Windows 10 1903 构建号下限（序号 135 演进为 `SetPreferredAppMode`）。
const WIN10_1903_BUILD: u32 = 18362;
/// `uxtheme.dll` `PreferredAppMode::ForceDark` 取值。
const PREFERRED_APP_MODE_FORCE_DARK: i32 = 2;
/// `uxtheme.dll` `PreferredAppMode::ForceLight` 取值。
const PREFERRED_APP_MODE_FORCE_LIGHT: i32 = 3;
/// `uxtheme.dll` `RefreshImmersiveColorPolicyState` 导出序号。
const UXTHEME_REFRESH_IMMERSIVE_COLOR_POLICY_STATE: u16 = 104;
/// `uxtheme.dll` `AllowDarkModeForApp`（1809）/ `SetPreferredAppMode`（1903+）导出序号。
const UXTHEME_APP_DARK_MODE_ORDINAL: u16 = 135;
/// `uxtheme.dll` `FlushMenuThemes` 导出序号。
const UXTHEME_FLUSH_MENU_THEMES: u16 = 136;

type RawFarProc = unsafe extern "system" fn() -> isize;
type AllowDarkModeForAppFn = unsafe extern "system" fn(BOOL) -> u8;
type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
type RefreshImmersiveColorPolicyStateFn = unsafe extern "system" fn();
type FlushMenuThemesFn = unsafe extern "system" fn();

/// 进程级 Win32 原生菜单暗色模式适配策略。
///
/// 仅限本文件内使用，用于按真实 Windows NT 版本选择 `uxtheme.dll` 序号 135 的调用签名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppDarkModeStrategy {
    /// Windows 10 1809 之前的系统版本，无原生暗色菜单接口；由 `uxtheme_dark_mode_api` 消费并跳过。
    Unsupported,
    /// Windows 10 1809（17763..18362），序号 135 对应 `AllowDarkModeForApp`；由 `uxtheme_dark_mode_api` 消费。
    AllowDarkModeForApp,
    /// Windows 10 1903+ 与 Windows 11，序号 135 对应 `SetPreferredAppMode`；由 `uxtheme_dark_mode_api` 消费。
    SetPreferredAppMode,
}

/// `uxtheme.dll` 序号 135 已解析的函数指针包装。
///
/// 仅限本文件内使用，随 `UxThemeDarkModeApi` 常驻进程生命周期。
enum AppModeSetter {
    /// Windows 10 1809 的 `AllowDarkModeForApp(BOOL) -> u8` 入口；在 `set_app_dark_mode` 中调用。
    AllowDarkModeForApp(AllowDarkModeForAppFn),
    /// Windows 10 1903+ 的 `SetPreferredAppMode(i32) -> i32` 入口；在 `set_app_dark_mode` 中调用。
    SetPreferredAppMode(SetPreferredAppModeFn),
}

/// 进程级 `uxtheme.dll` 原生菜单深浅色接口缓存。
///
/// 仅限本文件内使用，由 `OnceLock` 延迟加载并复用至进程退出。
struct UxThemeDarkModeApi {
    /// 设置进程首选深浅色模式的入口（序号 135）。
    setter: AppModeSetter,
    /// 刷新系统沉浸式配色策略状态的入口（序号 104）；未导出时为 None。
    refresh_policy: Option<RefreshImmersiveColorPolicyStateFn>,
    /// 清空原生弹出菜单主题缓存的入口（序号 136）；未导出时为 None。
    flush_menu_themes: Option<FlushMenuThemesFn>,
}

/// 按系统版本号判定应使用的 `uxtheme.dll` 暗色模式策略。
/// 参数：major - NT 主版本号；build - 去除高位标志后的真实构建号。
/// 返回：对应系统版本的适配策略。
fn app_dark_mode_strategy(major: u32, build: u32) -> AppDarkModeStrategy {
    if major > 10 || (major == 10 && build >= WIN10_1903_BUILD) {
        AppDarkModeStrategy::SetPreferredAppMode
    } else if major == 10 && build >= WIN10_1809_BUILD {
        AppDarkModeStrategy::AllowDarkModeForApp
    } else {
        AppDarkModeStrategy::Unsupported
    }
}

/// 查询真实 Windows NT 主版本号与构建号（绕过 manifest 版本伪装）。
/// 返回：`Some((major, build))`；无法解析 `ntdll.dll::RtlGetNtVersionNumbers` 时返回 None。
fn windows_nt_version() -> Option<(u32, u32)> {
    type RtlGetNtVersionNumbersFn = unsafe extern "system" fn(*mut u32, *mut u32, *mut u32);

    let ntdll = unsafe { GetModuleHandleA(PCSTR::from_raw(c"ntdll.dll".as_ptr().cast())) }.ok()?;
    let proc = unsafe {
        GetProcAddress(
            ntdll,
            PCSTR::from_raw(c"RtlGetNtVersionNumbers".as_ptr().cast()),
        )
    }?;
    let get_version: RtlGetNtVersionNumbersFn = unsafe { std::mem::transmute(proc) };
    let (mut major, mut minor, mut build) = (0u32, 0u32, 0u32);
    unsafe { get_version(&mut major, &mut minor, &mut build) };
    // RtlGetNtVersionNumbers 会在 build 高 4 位写入构建类型标志（如 0xF000_0000）。
    Some((major, build & 0x0FFF_FFFF))
}

/// 从 System32 延迟加载并缓存 `uxtheme.dll` 模块句柄（常驻进程生命周期）。
/// 返回：有效模块句柄；加载失败时返回 None。
fn uxtheme_module() -> Option<HMODULE> {
    static UXTHEME: OnceLock<isize> = OnceLock::new();
    let raw = *UXTHEME.get_or_init(|| {
        unsafe { LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map(|module| module.0 as isize)
            .unwrap_or(0)
    });
    (raw != 0).then_some(HMODULE(raw as *mut c_void))
}

/// 按序号从 `uxtheme.dll` 解析导出函数地址。
/// 参数：module - 已加载的 `uxtheme.dll` 句柄；ordinal - 导出序号。
/// 返回：原始函数指针；未导出时返回 None。
fn resolve_uxtheme_ordinal(module: HMODULE, ordinal: u16) -> Option<RawFarProc> {
    unsafe {
        GetProcAddress(
            module,
            PCSTR::from_raw(std::ptr::without_provenance::<u8>(usize::from(ordinal))),
        )
    }
}

/// 解析并缓存 `uxtheme.dll` 原生菜单深浅色接口。
/// 返回：当前系统支持且解析成功时返回静态引用；不支持或缺失导出时返回 None。
fn uxtheme_dark_mode_api() -> Option<&'static UxThemeDarkModeApi> {
    static API: OnceLock<Option<UxThemeDarkModeApi>> = OnceLock::new();
    API.get_or_init(|| {
        let (major, build) = windows_nt_version()?;
        let strategy = app_dark_mode_strategy(major, build);
        if strategy == AppDarkModeStrategy::Unsupported {
            return None;
        }
        let module = uxtheme_module()?;
        let setter_proc = resolve_uxtheme_ordinal(module, UXTHEME_APP_DARK_MODE_ORDINAL)?;
        let setter = match strategy {
            AppDarkModeStrategy::SetPreferredAppMode => {
                AppModeSetter::SetPreferredAppMode(unsafe {
                    std::mem::transmute::<RawFarProc, SetPreferredAppModeFn>(setter_proc)
                })
            }
            AppDarkModeStrategy::AllowDarkModeForApp => {
                AppModeSetter::AllowDarkModeForApp(unsafe {
                    std::mem::transmute::<RawFarProc, AllowDarkModeForAppFn>(setter_proc)
                })
            }
            AppDarkModeStrategy::Unsupported => return None,
        };
        let refresh_policy =
            resolve_uxtheme_ordinal(module, UXTHEME_REFRESH_IMMERSIVE_COLOR_POLICY_STATE).map(
                |proc| unsafe {
                    std::mem::transmute::<RawFarProc, RefreshImmersiveColorPolicyStateFn>(proc)
                },
            );
        let flush_menu_themes = resolve_uxtheme_ordinal(module, UXTHEME_FLUSH_MENU_THEMES)
            .map(|proc| unsafe { std::mem::transmute::<RawFarProc, FlushMenuThemesFn>(proc) });
        Some(UxThemeDarkModeApi {
            setter,
            refresh_policy,
            flush_menu_themes,
        })
    })
    .as_ref()
}

/// 同步进程级 Win32 原生菜单深浅色模式并刷新菜单主题缓存（驱动系统托盘右键菜单）。
/// 参数：dark - 当前是否启用深色模式。
/// 返回：无；系统版本低于 Windows 10 1809 或接口缺失时静默忽略。
pub fn set_app_dark_mode(dark: bool) {
    #[cfg(test)]
    let _test_guard = acquire_app_dark_mode_lock_if_unheld();
    let Some(api) = uxtheme_dark_mode_api() else {
        return;
    };
    unsafe {
        match api.setter {
            AppModeSetter::SetPreferredAppMode(set_preferred) => {
                let mode = if dark {
                    PREFERRED_APP_MODE_FORCE_DARK
                } else {
                    PREFERRED_APP_MODE_FORCE_LIGHT
                };
                let _ = set_preferred(mode);
            }
            AppModeSetter::AllowDarkModeForApp(allow_dark) => {
                let _ = allow_dark(BOOL::from(dark));
            }
        }
        if let Some(refresh_policy) = api.refresh_policy {
            refresh_policy();
        }
        if let Some(flush_menu_themes) = api.flush_menu_themes {
            flush_menu_themes();
        }
    }
}

/// 同步 Win32 窗口的 DWM 沉浸式深色模式属性（边框、阴影与原生标题栏）。
/// 参数：hwnd - 顶层窗口句柄；dark - 是否启用深色。
/// 返回：无；句柄无效或旧版 Windows 不支持时忽略。
pub fn set_window_dark_mode(hwnd: isize, dark: bool) {
    if hwnd == 0 {
        return;
    }
    let value = BOOL::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            HWND(hwnd as *mut _),
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&value as *const BOOL) as *const c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

/// 显示并前置激活窗口，确保系统键盘焦点真正交接到目标窗口。
///
/// 先常规调用 `SetForegroundWindow`；若被 Windows 前台锁拦截（如双击 Ctrl Raw Input、
/// 托盘双击、热键延迟或后台唤起），则短暂附着当前前台窗口线程输入队列完成前置激活，
/// 仍被 UIPI/跨完整性级别拒绝时以单次无激活副作用的 `Alt` 释放事件兜底重试。
/// 参数：`hwnd` - 顶层窗口句柄。
/// 返回：无。
pub fn show_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let window = HWND(hwnd as *mut _);
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        let _ = ShowWindow(window, SW_SHOW);
        let _ = BringWindowToTop(window);
        if SetForegroundWindow(window).as_bool() && GetForegroundWindow() == window {
            let _ = SetActiveWindow(window);
            let _ = SetFocus(Some(window));
            return;
        }

        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if fg.is_invalid() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let attached =
            fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool();

        let _ = BringWindowToTop(window);
        let _ = SetForegroundWindow(window);
        let _ = SetActiveWindow(window);
        let _ = SetFocus(Some(window));

        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }

        if GetForegroundWindow() != window {
            let inputs = [INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_MENU,
                        dwFlags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            }];
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            let _ = BringWindowToTop(window);
            let _ = SetForegroundWindow(window);
            let _ = SetActiveWindow(window);
            let _ = SetFocus(Some(window));
        }

        if GetForegroundWindow() != window {
            tracing::debug!(hwnd, "show_window: 前台窗口仍未切换至目标句柄");
        }
    }
}

/// 设置窗口标题。
/// 参数：hwnd - 顶层窗口句柄；title - 新标题。
/// 返回：无；句柄无效或 Win32 调用失败时忽略。
pub fn set_window_title(hwnd: isize, title: &str) {
    if hwnd == 0 {
        return;
    }
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(wide.as_ptr()));
    }
}

/// 为顶层窗口设置 Win32 大/小图标（`WM_SETICON`），使任务栏与 Alt+Tab 展示应用图标。
/// 参数：hwnd - 顶层窗口句柄；icon_path - `.ico` 图标文件路径。
/// 返回：至少成功设置一个图标时返回 true；句柄无效、路径为空或加载失败时返回 false。
pub fn set_window_icon(hwnd: isize, icon_path: &str) -> bool {
    if hwnd == 0 || icon_path.trim().is_empty() {
        return false;
    }
    let Some((big_icon, small_icon)) = load_cached_window_icons(icon_path) else {
        return false;
    };
    let window = HWND(hwnd as *mut _);
    unsafe {
        if big_icon != 0 {
            let _ = SendMessageW(
                window,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(big_icon)),
            );
        }
        if small_icon != 0 {
            let _ = SendMessageW(
                window,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(small_icon)),
            );
        }
    }
    big_icon != 0 || small_icon != 0
}

/// 从磁盘加载并缓存 `.ico` 的大图标（任务栏/Alt+Tab）和小图标（标题栏）。
/// 参数：icon_path - `.ico` 文件路径。
/// 返回：成功加载至少一个图标时返回 `Some((big, small))`；均失败返回 None。
fn load_cached_window_icons(icon_path: &str) -> Option<(isize, isize)> {
    let cache = WINDOW_ICON_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(pair) = cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(icon_path)
        .copied()
    {
        return Some(pair);
    }

    let wide: Vec<u16> = icon_path.encode_utf16().chain(std::iter::once(0)).collect();
    let big_w = unsafe { GetSystemMetrics(SM_CXICON) }.max(0);
    let big_h = unsafe { GetSystemMetrics(SM_CYICON) }.max(0);
    let small_w = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(0);
    let small_h = unsafe { GetSystemMetrics(SM_CYSMICON) }.max(0);

    let big = load_icon_handle(&wide, big_w, big_h);
    let small = load_icon_handle(&wide, small_w, small_h).or(big);
    let big = big.or(small);
    let (Some(big_icon), Some(small_icon)) = (big, small) else {
        tracing::warn!("加载窗口图标失败: {icon_path}");
        return None;
    };

    let mut guard = cache.lock().unwrap_or_else(|error| error.into_inner());
    let (resolved, duplicate_to_destroy) =
        insert_or_dedup_icon_pair(&mut guard, icon_path.to_string(), (big_icon, small_icon));
    drop(guard);
    if let Some((dup_big, dup_small)) = duplicate_to_destroy {
        destroy_icon_pair(dup_big, dup_small);
    }
    Some(resolved)
}

/// 将新加载的图标句柄对写入缓存；若同路径已被并发线程先一步写入，则保留既有句柄并返回待销毁的重复句柄对。
/// 参数：map - 进程级图标句柄缓存表；key - 图标路径键；candidate - 本线程新加载的 `(big, small)`。
/// 返回：`(最终使用的句柄对, 需要销毁的重复句柄对)`。
fn insert_or_dedup_icon_pair(
    map: &mut HashMap<String, (isize, isize)>,
    key: String,
    candidate: (isize, isize),
) -> ((isize, isize), Option<(isize, isize)>) {
    match map.entry(key) {
        Entry::Occupied(existing) => (*existing.get(), Some(candidate)),
        Entry::Vacant(slot) => {
            slot.insert(candidate);
            (candidate, None)
        }
    }
}

/// 销毁并发竞态产生的冗余 `HICON` 句柄，自动跳过空句柄并在大小图标复用同一句柄时去重。
/// 参数：big_icon - 大图标原始句柄；small_icon - 小图标原始句柄。
/// 返回：无。
fn destroy_icon_pair(big_icon: isize, small_icon: isize) {
    unsafe {
        if big_icon != 0 {
            let _ = DestroyIcon(HICON(big_icon as *mut c_void));
        }
        if small_icon != 0 && small_icon != big_icon {
            let _ = DestroyIcon(HICON(small_icon as *mut c_void));
        }
    }
}

/// 调用 `LoadImageW` 按目标尺寸加载单个 `.ico` 句柄。
/// 参数：wide_path - 以 NUL 结尾的 UTF-16 路径；width/height - 目标像素尺寸（为 0 时用默认尺寸）。
/// 返回：有效非空句柄；加载失败返回 None。
fn load_icon_handle(wide_path: &[u16], width: i32, height: i32) -> Option<isize> {
    let flags = if width == 0 || height == 0 {
        LR_LOADFROMFILE | LR_DEFAULTSIZE
    } else {
        LR_LOADFROMFILE
    };
    let handle = unsafe {
        LoadImageW(
            None,
            PCWSTR(wide_path.as_ptr()),
            IMAGE_ICON,
            width,
            height,
            flags,
        )
    }
    .ok()?;
    if handle.is_invalid() {
        return None;
    }
    let raw = handle.0 as isize;
    (raw != 0).then_some(raw)
}

/// 隐藏窗口。
/// 参数：hwnd - 顶层窗口句柄。
/// 返回：无。
pub fn hide_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = ShowWindow(
            HWND(hwnd as *mut _),
            windows::Win32::UI::WindowsAndMessaging::SW_HIDE,
        );
    }
}

/// 窗口当前是否可见且未最小化。
/// 参数：hwnd - 顶层窗口句柄。
/// 返回：可见返回 true。
pub fn is_window_visible(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let window = HWND(hwnd as *mut _);
    unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() }
}

/// 设置窗口物理坐标，保持尺寸与 Z 序。
/// 参数：hwnd - 顶层窗口句柄；x/y - 物理像素坐标。
/// 返回：无。
pub fn set_window_position(hwnd: isize, x: i32, y: i32) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut _),
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 读取窗口左上角物理坐标。
/// 参数：hwnd - 顶层窗口句柄。
/// 返回：窗口存在时返回 (x, y)。
pub fn window_position(hwnd: isize) -> Option<(i32, i32)> {
    if hwnd == 0 {
        return None;
    }
    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(HWND(hwnd as *mut _), &mut rect).ok()?;
    }
    Some((rect.left, rect.top))
}

/// 在给定显示器工作区矩形中计算窗口居中的物理左上角坐标。
pub(crate) fn compute_centered_origin(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    win_width: i32,
    win_height: i32,
) -> (i32, i32) {
    let work_w = (work_right - work_left).max(0);
    let work_h = (work_bottom - work_top).max(0);
    let x = work_left + (work_w - win_width) / 2;
    let y = work_top + (work_h - win_height) / 2;
    (x.max(work_left), y.max(work_top))
}

/// 将指定窗口按物理像素精确居中到当前活跃显示器（优先鼠标所在屏，回落主屏）的工作区中央。
/// 参数：hwnd - 顶层窗口句柄。
/// 返回：无；句柄无效或查询失败时静默忽略。
pub fn center_window_on_active_monitor(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let window = HWND(hwnd as *mut _);
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(window, &mut rect) }.is_err() {
        return;
    }
    let win_w = (rect.right - rect.left).max(0);
    let win_h = (rect.bottom - rect.top).max(0);

    let mut cursor = POINT::default();
    let hmonitor = if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
        unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) }
    } else {
        unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
    };
    if hmonitor.0.is_null() {
        return;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        return;
    }
    let (x, y) = compute_centered_origin(
        info.rcWork.left,
        info.rcWork.top,
        info.rcWork.right,
        info.rcWork.bottom,
        win_w,
        win_h,
    );
    unsafe {
        let _ = SetWindowPos(
            window,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 读取指定窗口所在显示器与有效 DPI。
/// 参数：hwnd - 顶层窗口句柄。
/// 返回：窗口所在显示器信息；句柄无效时 None。
pub fn window_monitor_info(hwnd: isize) -> Option<MonitorInfo> {
    if hwnd == 0 {
        return None;
    }
    let hmonitor = unsafe { MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST) };
    monitor_info_from_handle(hmonitor)
}

/// 读取鼠标所在显示器与有效 DPI。
/// 返回：鼠标所在显示器信息；无法读取光标时 None。
pub fn cursor_monitor_info() -> Option<MonitorInfo> {
    let mut point = POINT::default();
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return None;
    }
    let hmonitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    monitor_info_from_handle(hmonitor)
}

/// 从显示器句柄读取边界与 DPI。
/// 参数：hmonitor - 显示器句柄。
/// 返回：显示器信息；无效句柄或查询失败时 None。
fn monitor_info_from_handle(hmonitor: HMONITOR) -> Option<MonitorInfo> {
    if hmonitor.0.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        return None;
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let _ = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    Some(MonitorInfo {
        x: info.rcMonitor.left,
        y: info.rcMonitor.top,
        width: (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32,
        height: (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32,
        scale_factor: dpi_x as f64 / 96.0,
    })
}

/// 读取主显示器与有效 DPI。
/// 返回：主显示器信息；系统未返回主显示器时 None。
pub fn primary_monitor_info() -> Option<MonitorInfo> {
    let hmonitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    monitor_info_from_handle(hmonitor)
}

/// 枚举显示器与有效 DPI。
/// 返回：物理像素边界与缩放因子；枚举失败返回空列表。
pub fn monitor_info() -> Vec<MonitorInfo> {
    let mut monitors = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM((&mut monitors as *mut Vec<MonitorInfo>) as isize),
        );
    }
    monitors
}

/// `EnumDisplayMonitors` 回调：把单个显示器写入收集表。
/// 参数：hmonitor - 显示器句柄；其余为 Win32 回调参数；data - 收集表指针。
/// 返回：TRUE 表示继续枚举。
unsafe extern "system" fn collect_monitor(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: EnumDisplayMonitors 同步回调期间 data 指向调用方栈上的 Vec<MonitorInfo>。
    let monitors = unsafe { &mut *(data.0 as *mut Vec<MonitorInfo>) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        return BOOL(1);
    }

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let _ = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };

    monitors.push(MonitorInfo {
        x: info.rcMonitor.left,
        y: info.rcMonitor.top,
        width: (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32,
        height: (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32,
        scale_factor: dpi_x as f64 / 96.0,
    });
    BOOL(1)
}

#[cfg(test)]
static APP_DARK_MODE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
thread_local! {
    /// 标记当前测试线程是否已通过 [`AppDarkModeTestGuard`] 持有进程深色模式互斥锁，
    /// 避免断言测试体内调用 `set_app_dark_mode` 时发生同线程自锁。
    static APP_DARK_MODE_LOCK_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 进程级 Win32 原生菜单深浅色测试独占守卫（仅测试构建存在）。
///
/// 持有期间阻塞其他并发测试线程调用 `set_app_dark_mode`，防止并发 UI 测试初始化覆盖进程全局 `uxtheme` 状态。
#[cfg(test)]
pub(crate) struct AppDarkModeTestGuard {
    /// 底层互斥守卫；按 Rust Drop 顺序在 `Drop::drop` 清除线程局部标记后再释放锁。
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for AppDarkModeTestGuard {
    fn drop(&mut self) {
        APP_DARK_MODE_LOCK_HELD.with(|held| held.set(false));
    }
}

/// 获取进程级 Win32 深色模式测试独占守卫（仅测试构建存在）。
///
/// 返回：离开作用域后自动释放互斥锁的 [`AppDarkModeTestGuard`]。
#[cfg(test)]
pub(crate) fn lock_app_dark_mode_for_test() -> AppDarkModeTestGuard {
    debug_assert!(
        !APP_DARK_MODE_LOCK_HELD.with(|held| held.get()),
        "不可在同一测试线程重复获取 AppDarkModeTestGuard"
    );
    let guard = APP_DARK_MODE_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    APP_DARK_MODE_LOCK_HELD.with(|held| held.set(true));
    AppDarkModeTestGuard { _guard: guard }
}

/// 在测试构建中为未持有独占守卫的调用方临时加锁，确保并发 UI 测试与深浅色断言测试串行访问 `uxtheme`。
///
/// 返回：当前线程已持锁时返回 `None`，否则返回临时互斥守卫。
#[cfg(test)]
fn acquire_app_dark_mode_lock_if_unheld() -> Option<std::sync::MutexGuard<'static, ()>> {
    if APP_DARK_MODE_LOCK_HELD.with(|held| held.get()) {
        None
    } else {
        Some(
            APP_DARK_MODE_TEST_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
}

/// 查询 `uxtheme.dll` 当前进程是否允许深色模式（序号 139 `IsDarkModeAllowedForApp`）。
/// 返回：解析成功时返回进程深色允许状态；旧版系统或未导出时返回 None。
#[cfg(test)]
pub(crate) fn is_dark_mode_allowed_for_app() -> Option<bool> {
    const UXTHEME_IS_DARK_MODE_ALLOWED_FOR_APP: u16 = 139;
    type IsDarkModeAllowedForAppFn = unsafe extern "system" fn() -> u8;

    let module = uxtheme_module()?;
    let proc = resolve_uxtheme_ordinal(module, UXTHEME_IS_DARK_MODE_ALLOWED_FOR_APP)?;
    let query: IsDarkModeAllowedForAppFn = unsafe { std::mem::transmute(proc) };
    Some(unsafe { query() } != 0)
}

#[cfg(test)]
mod tests {
    use super::{
        AppDarkModeStrategy, app_dark_mode_strategy, compute_centered_origin,
        is_dark_mode_allowed_for_app, lock_app_dark_mode_for_test, set_app_dark_mode,
        set_window_icon,
    };
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, HTCAPTION, ICON_BIG, ICON_SMALL, IsZoomed,
        SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_GETICON, WM_NCLBUTTONDBLCLK,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::PCWSTR;

    #[test]
    fn compute_centered_origin_centers_and_clamps_to_work_area() {
        assert_eq!(
            compute_centered_origin(0, 0, 1920, 1040, 1150, 650),
            (385, 195)
        );
        // 副屏位于主屏左侧（负坐标）
        assert_eq!(
            compute_centered_origin(-1920, 0, 0, 1040, 1150, 650),
            (-1535, 195)
        );
        // 窗口大于屏幕工作区时钳位到左上角，不越界
        assert_eq!(
            compute_centered_origin(100, 50, 900, 650, 1150, 700),
            (100, 50)
        );
    }

    #[test]
    fn set_window_icon_assigns_big_and_small_icons_on_top_level_window() {
        let icon_path = concat!(env!("CARGO_MANIFEST_DIR"), "/icons/icon.ico");
        assert!(!set_window_icon(0, icon_path));
        assert!(!set_window_icon(1, ""));
        assert!(!set_window_icon(1, "Z:\\nonexistent\\icon.ico"));

        let class_name: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let title: Vec<u16> = "HareIconTest"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create probe window");

        let applied = set_window_icon(hwnd.0 as isize, icon_path);
        let big = unsafe {
            SendMessageW(
                hwnd,
                WM_GETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(0)),
            )
        };
        let small = unsafe {
            SendMessageW(
                hwnd,
                WM_GETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(0)),
            )
        };
        let _ = unsafe { DestroyWindow(hwnd) };

        assert!(applied, "expected icon.ico to be loaded and applied");
        assert_ne!(big.0, 0, "expected non-null ICON_BIG handle");
        assert_ne!(small.0, 0, "expected non-null ICON_SMALL handle");
    }

    #[test]
    fn app_dark_mode_strategy_matches_windows_builds() {
        assert_eq!(
            app_dark_mode_strategy(6, 7601),
            AppDarkModeStrategy::Unsupported
        );
        assert_eq!(
            app_dark_mode_strategy(10, 17134),
            AppDarkModeStrategy::Unsupported
        );
        assert_eq!(
            app_dark_mode_strategy(10, 17763),
            AppDarkModeStrategy::AllowDarkModeForApp
        );
        assert_eq!(
            app_dark_mode_strategy(10, 18361),
            AppDarkModeStrategy::AllowDarkModeForApp
        );
        assert_eq!(
            app_dark_mode_strategy(10, 18362),
            AppDarkModeStrategy::SetPreferredAppMode
        );
        assert_eq!(
            app_dark_mode_strategy(10, 26300),
            AppDarkModeStrategy::SetPreferredAppMode
        );
        assert_eq!(
            app_dark_mode_strategy(11, 0),
            AppDarkModeStrategy::SetPreferredAppMode
        );
    }

    #[test]
    fn set_app_dark_mode_toggles_process_menu_dark_mode() {
        let _guard = lock_app_dark_mode_for_test();
        let Some(_) = is_dark_mode_allowed_for_app() else {
            return;
        };

        set_app_dark_mode(true);
        assert_eq!(is_dark_mode_allowed_for_app(), Some(true));

        set_app_dark_mode(false);
        assert_eq!(is_dark_mode_allowed_for_app(), Some(false));

        set_app_dark_mode(true);
        assert_eq!(is_dark_mode_allowed_for_app(), Some(true));
    }

    #[test]
    fn set_app_dark_mode_waits_while_test_guard_is_held() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let guard = lock_app_dark_mode_for_test();
        let Some(_) = is_dark_mode_allowed_for_app() else {
            return;
        };

        set_app_dark_mode(true);
        assert_eq!(is_dark_mode_allowed_for_app(), Some(true));

        let started = Arc::new(Barrier::new(2));
        let finished = Arc::new(AtomicBool::new(false));
        let started_bg = Arc::clone(&started);
        let finished_bg = Arc::clone(&finished);
        let handle = std::thread::spawn(move || {
            started_bg.wait();
            set_app_dark_mode(false);
            finished_bg.store(true, Ordering::Release);
        });

        started.wait();
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !finished.load(Ordering::Acquire),
            "持有独占守卫期间，并发线程的 set_app_dark_mode 必须阻塞等待"
        );
        assert_eq!(is_dark_mode_allowed_for_app(), Some(true));

        drop(guard);
        handle
            .join()
            .expect("并发 set_app_dark_mode 线程不应 panic");
        assert!(finished.load(Ordering::Acquire));
    }

    #[test]
    fn popup_window_dblclick_htcaption_does_not_maximize() {
        let class_name: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let title: Vec<u16> = "HareDblClickProbe"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WINDOW_STYLE(0),
                100,
                100,
                680,
                60,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create popup probe window");

        super::configure_launcher(hwnd.0 as isize);
        unsafe {
            let _ = DefWindowProcW(
                hwnd,
                WM_NCLBUTTONDBLCLK,
                WPARAM(HTCAPTION as usize),
                LPARAM(0),
            );
        }
        let zoomed = unsafe { IsZoomed(hwnd).as_bool() };
        let _ = unsafe { DestroyWindow(hwnd) };
        assert!(
            !zoomed,
            "无最大化按钮的搜索弹窗双击 HTCAPTION 不应触发最大化"
        );
    }

    #[test]
    fn is_hwnd_in_move_size_loop_returns_false_for_null_and_idle_window() {
        assert!(!super::is_hwnd_in_move_size_loop(0));
        let class_name: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                120,
                80,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create idle move probe window");
        assert!(!super::is_hwnd_in_move_size_loop(hwnd.0 as isize));
        let _ = unsafe { DestroyWindow(hwnd) };
    }

    #[test]
    fn icon_cache_entry_keeps_existing_and_reclaims_duplicate_handles() {
        let mut cache = std::collections::HashMap::new();
        let (first, dup1) =
            super::insert_or_dedup_icon_pair(&mut cache, "a.ico".to_string(), (101, 102));
        assert_eq!(first, (101, 102));
        assert_eq!(dup1, None);

        let (second, dup2) =
            super::insert_or_dedup_icon_pair(&mut cache, "a.ico".to_string(), (201, 202));
        assert_eq!(
            second,
            (101, 102),
            "已存在缓存条目时必须保留既有 HICON 句柄"
        );
        assert_eq!(
            dup2,
            Some((201, 202)),
            "并发竞态产生的新句柄对必须返回给调用方销毁"
        );

        // 验证真实 HICON 加载、去重销毁（big == small）与零句柄安全跳过。
        let icon_path = concat!(env!("CARGO_MANIFEST_DIR"), "/icons/icon.ico");
        let wide: Vec<u16> = icon_path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = super::load_icon_handle(&wide, 32, 32).expect("load test icon");
        super::destroy_icon_pair(handle, handle);
        super::destroy_icon_pair(0, 0);
    }
}
