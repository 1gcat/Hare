//! GPUI 搜索窗的 Linux 窗口适配（X11 控制 + Wayland 销毁/重建）。
//!
//! X11：用 x11rb 做显示/隐藏/置顶/移动。
//! Wayland：原生句柄无法映射为 X11 hwnd；`xdg_toplevel.set_minimized` 没有 unset，
//! 且 `activate` 依赖用户交互 serial，因此显隐改为销毁/重建 toplevel。
//! 后端判定必须以 `RawWindowHandle` 为准，不读 `WAYLAND_DISPLAY`。
//! （GPUI `select_backend` 虽也优先 `WAYLAND_DISPLAY`，但显隐/选窗参数以句柄校准，
//! 避免「环境变量有 Wayland、实际却连上 X11」或相反时的策略错位。）

use hare_plugin_api::services::window::MonitorInfo;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ConnectionExt as _, EventMask, StackMode};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

static WAYLAND_WARNED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// 线程级 X11 短路连接缓存，保证 60fps 客户端拖动平滑且避免递归调用 `BorrowMutError`。
    static X11_CONN: RefCell<Option<(RustConnection, usize)>> = const { RefCell::new(None) };
}

/// 复用当前线程缓存的 X11 连接执行请求；若连接失效则自动重建并重试一次。
/// 参数：f - 使用连接与默认屏幕索引执行 X11 请求的回调。
/// 返回：请求成功时返回 `Some(T)`；连接或请求失败时返回 `None`。
fn with_conn<T>(mut f: impl FnMut(&RustConnection, usize) -> Option<T>) -> Option<T> {
    let cached = X11_CONN.with(|slot| slot.borrow_mut().take());
    if let Some((conn, screen)) = cached {
        if let Some(res) = f(&conn, screen) {
            X11_CONN.with(|slot| *slot.borrow_mut() = Some((conn, screen)));
            return Some(res);
        }
    }
    let (conn, screen) = RustConnection::connect(None).ok()?;
    let res = f(&conn, screen);
    if res.is_some() {
        X11_CONN.with(|slot| *slot.borrow_mut() = Some((conn, screen)));
    }
    res
}

/// GPUI 窗口实际使用的 Linux 原生后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxWindowBackend {
    /// Xlib/Xcb 窗口；`hwnd` 为 X11 window id。
    X11 { hwnd: isize },
    /// 原生 Wayland surface；无可用的 X11 句柄。
    Wayland,
}

/// 根据窗口实际拿到的原生句柄判定后端（不读环境变量）。
pub fn window_backend(window: &gpui_kit::Window) -> Option<LinuxWindowBackend> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xlib(h) => Some(LinuxWindowBackend::X11 {
            hwnd: h.window as isize,
        }),
        RawWindowHandle::Xcb(h) => Some(LinuxWindowBackend::X11 {
            hwnd: h.window.get() as isize,
        }),
        RawWindowHandle::Wayland(_) => {
            if !WAYLAND_WARNED.swap(true, Ordering::Relaxed) {
                tracing::info!(
                    "检测到 Wayland 窗口句柄：X11 窗口控制不可用；显隐走销毁/重建 toplevel"
                );
            }
            Some(LinuxWindowBackend::Wayland)
        }
        _ => {
            tracing::warn!("未知的 Linux 窗口句柄类型，窗口控制将不可用");
            None
        }
    }
}

/// 从 GPUI 窗口读取原生窗口 id（仅 X11 有效）。
#[allow(dead_code)]
pub fn window_hwnd(window: &gpui_kit::Window) -> Option<isize> {
    match window_backend(window)? {
        LinuxWindowBackend::X11 { hwnd } => Some(hwnd),
        LinuxWindowBackend::Wayland => None,
    }
}

/// 当前平台是否支持基于命中测试（`WindowControlArea::Drag`）的原生拖动。
/// 参数：_window - 当前 GPUI 窗口。
/// 返回：Linux（X11/Wayland）统一使用显式指针启动或客户端拖动，返回 `false`。
pub fn supports_hit_test_drag(_window: &gpui_kit::Window) -> bool {
    false
}

/// 当前窗口是否采用客户端全局指针增量拖动。
/// 参数：window - 当前 GPUI 窗口。
/// 返回：仅当原生后端为 X11（`override_redirect` 弹窗）时返回 `true`；Wayland 返回 `false`。
pub fn uses_client_drag(window: &gpui_kit::Window) -> bool {
    matches!(window_backend(window), Some(LinuxWindowBackend::X11 { .. }))
}

/// 查询当前鼠标光标的 X11 全局物理根坐标。
/// 返回：X11 会话查询成功时返回 `Some((x, y))`；连接或查询失败返回 `None`。
pub fn cursor_root_position() -> Option<(i32, i32)> {
    with_conn(|conn, screen_num| {
        let root = conn.setup().roots.get(screen_num)?.root;
        let pointer = conn.query_pointer(root).ok()?.reply().ok()?;
        Some((i32::from(pointer.root_x), i32::from(pointer.root_y)))
    })
}

/// 在 Wayland 下委派合成器执行原生窗口拖动（`xdg_toplevel._move`）；X11 由客户端增量拖动路径接管。
/// 参数：window - 当前 GPUI 窗口。
/// 返回：无。
pub fn start_window_move(window: &gpui_kit::Window) {
    if matches!(window_backend(window), Some(LinuxWindowBackend::Wayland)) {
        window.start_window_move();
    }
}

/// 查询当前窗口是否正处于系统级模态移动循环中。
/// 参数：_window - 当前 GPUI 窗口。
/// 返回：Linux X11 由客户端跟踪、Wayland 由合成器托管且不暴露模态移动状态，始终返回 `None`。
pub fn os_drag_active(_window: &gpui_kit::Window) -> Option<bool> {
    None
}

/// 与 `gpui-component` 的 `WindowBorder::SHADOW_SIZE` 保持一致（Linux Client 装饰阴影）。
pub const LINUX_CSD_SHADOW_PX: f32 = 20.0;

/// 把内容尺寸换算成含 CSD 阴影的外框尺寸。
/// Client 装饰下 Root 的 `window_border` 会在四边各留出阴影区；若不加外扩，
/// 搜索条等矮窗会被压成一条细带（约 `height - 40`）。
pub fn csd_outer_size(window: &gpui_kit::Window, width: f32, height: f32) -> (f32, f32) {
    use gpui_kit::Decorations;
    match window.window_decorations() {
        Decorations::Client { .. } => {
            let inset = window
                .client_inset()
                .map(f32::from)
                .unwrap_or(LINUX_CSD_SHADOW_PX);
            (width + inset * 2.0, height + inset * 2.0)
        }
        Decorations::Server => (width, height),
    }
}

/// 尚无 Window 句柄时，按是否预期走 Wayland Client CSD 估算外框尺寸。
pub fn csd_outer_size_hint(wayland_client_csd: bool, width: f32, height: f32) -> (f32, f32) {
    if wayland_client_csd {
        (
            width + LINUX_CSD_SHADOW_PX * 2.0,
            height + LINUX_CSD_SHADOW_PX * 2.0,
        )
    } else {
        (width, height)
    }
}

fn xid(hwnd: isize) -> Option<u32> {
    if hwnd <= 0 {
        None
    } else {
        Some(hwnd as u32)
    }
}

pub fn configure_launcher(hwnd: isize) {
    let Some(window) = xid(hwnd) else { return };
    let _ = with_conn(|conn, screen_num| {
        let screen = &conn.setup().roots[screen_num];
        let atom_state = conn
            .intern_atom(false, b"_NET_WM_STATE")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let atom_above = conn
            .intern_atom(false, b"_NET_WM_STATE_ABOVE")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let atom_skip = conn
            .intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR")
            .ok()?
            .reply()
            .ok()?
            .atom;
        use x11rb::protocol::xproto::{ClientMessageData, ClientMessageEvent};
        let data = ClientMessageData::from([1u32, atom_above, atom_skip, 0, 0]);
        let event = ClientMessageEvent::new(32, window, atom_state, data);
        let _ = conn.send_event(
            false,
            screen.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
        let _ = conn.flush();
        Some(())
    });
}

/// Linux 原生托盘菜单由桌面环境主题控制，无需进程级原生菜单暗色模式切换。
/// 参数：_dark - 当前是否启用深色模式。
/// 返回：无。
pub fn set_app_dark_mode(_dark: bool) {}

pub fn set_window_dark_mode(_hwnd: isize, _dark: bool) {}

pub fn show_window(hwnd: isize) {
    let Some(window) = xid(hwnd) else {
        tracing::warn!(hwnd, "show_window: 无效 hwnd");
        return;
    };
    let ok = with_conn(|conn, screen_num| {
        let root = conn.setup().roots[screen_num].root;
        // Map 与后续操作分开 flush：configure/focus 失败时也不能丢掉 MapWindow。
        conn.map_window(window).ok()?;
        let _ = conn.flush();
        let _ = conn.configure_window(
            window,
            &xproto::ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        // 普通 WM 托管窗口（如设置窗）需经 _NET_ACTIVE_WINDOW 请求窗口管理器置前并授予输入焦点。
        if let Ok(cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") {
            if let Ok(reply) = cookie.reply() {
                let data = xproto::ClientMessageData::from([1u32, x11rb::CURRENT_TIME, 0, 0, 0]);
                let event = xproto::ClientMessageEvent::new(32, window, reply.atom, data);
                let _ = conn.send_event(
                    false,
                    root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    event,
                );
            }
        }
        // override-redirect 的 PopUp 不会吃 _NET_ACTIVE_WINDOW；必须 SetInputFocus，
        // 否则 Map 后马上失焦，SearchView::on_deactivated 会再次 Unmap。
        let _ = conn.set_input_focus(
            xproto::InputFocus::POINTER_ROOT,
            window,
            x11rb::CURRENT_TIME,
        );
        let _ = conn.flush();
        Some(())
    })
    .is_some();
    if !ok {
        tracing::warn!(hwnd, "show_window: X11 连接或 MapWindow 失败");
    }
}

pub fn set_window_title(hwnd: isize, title: &str) {
    let Some(window) = xid(hwnd) else { return };
    let _ = with_conn(|conn, _| {
        let _ = conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_NAME,
            xproto::AtomEnum::STRING,
            title.as_bytes(),
        );
        if let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_NAME") {
            if let Ok(reply) = cookie.reply() {
                if let Ok(utf8) = conn.intern_atom(false, b"UTF8_STRING") {
                    if let Ok(utf8_reply) = utf8.reply() {
                        let _ = conn.change_property8(
                            xproto::PropMode::REPLACE,
                            window,
                            reply.atom,
                            utf8_reply.atom,
                            title.as_bytes(),
                        );
                    }
                }
            }
        }
        let _ = conn.flush();
        Some(())
    });
}

pub fn set_window_icon(_hwnd: isize, _icon_path: &str) -> bool {
    false
}

pub fn hide_window(hwnd: isize) {
    let Some(window) = xid(hwnd) else {
        tracing::warn!(hwnd, "hide_window: 无效 hwnd");
        return;
    };
    let ok = with_conn(|conn, _| {
        conn.unmap_window(window).ok()?;
        let _ = conn.flush();
        Some(())
    })
    .is_some();
    if !ok {
        tracing::warn!(hwnd, "hide_window: X11 连接或 UnmapWindow 失败");
    }
}

pub fn is_window_visible(hwnd: isize) -> bool {
    let Some(window) = xid(hwnd) else {
        return false;
    };
    with_conn(|conn, _| {
        let attrs = conn.get_window_attributes(window).ok()?.reply().ok()?;
        Some(attrs.map_state == xproto::MapState::VIEWABLE)
    })
    .unwrap_or(false)
}

pub fn set_window_position(hwnd: isize, x: i32, y: i32) {
    let Some(window) = xid(hwnd) else { return };
    let _ = with_conn(|conn, _| {
        conn.configure_window(window, &xproto::ConfigureWindowAux::new().x(x).y(y))
            .ok()?;
        let _ = conn.flush();
        Some(())
    });
}

pub fn window_position(hwnd: isize) -> Option<(i32, i32)> {
    let window = xid(hwnd)?;
    with_conn(|conn, _| {
        let root = conn.setup().roots[0].root;
        let translated = conn
            .translate_coordinates(window, root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some((translated.dst_x as i32, translated.dst_y as i32))
    })
}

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

pub fn center_window_on_active_monitor(hwnd: isize) {
    let Some(window) = xid(hwnd) else { return };
    let Some(mon) = cursor_monitor_info().or_else(primary_monitor_info) else {
        return;
    };
    let _ = with_conn(|conn, _| {
        let geom = conn.get_geometry(window).ok()?.reply().ok()?;
        let (x, y) = compute_centered_origin(
            mon.x,
            mon.y,
            mon.x + mon.width as i32,
            mon.y + mon.height as i32,
            geom.width as i32,
            geom.height as i32,
        );
        conn.configure_window(window, &xproto::ConfigureWindowAux::new().x(x).y(y))
            .ok()?;
        let _ = conn.flush();
        Some(())
    });
}

pub fn window_monitor_info(hwnd: isize) -> Option<MonitorInfo> {
    let pos = window_position(hwnd)?;
    monitor_info()
        .into_iter()
        .find(|m| {
            pos.0 >= m.x
                && pos.1 >= m.y
                && pos.0 < m.x + m.width as i32
                && pos.1 < m.y + m.height as i32
        })
        .or_else(primary_monitor_info)
}

pub fn cursor_monitor_info() -> Option<MonitorInfo> {
    with_conn(|conn, screen_num| {
        let root = conn.setup().roots[screen_num].root;
        let pointer = conn.query_pointer(root).ok()?.reply().ok()?;
        let x = pointer.root_x as i32;
        let y = pointer.root_y as i32;
        monitor_info()
            .into_iter()
            .find(|m| x >= m.x && y >= m.y && x < m.x + m.width as i32 && y < m.y + m.height as i32)
            .or_else(primary_monitor_info)
    })
}

pub fn primary_monitor_info() -> Option<MonitorInfo> {
    monitor_info()
        .into_iter()
        .find(|m| m.x == 0 && m.y == 0)
        .or_else(|| monitor_info().into_iter().next())
}

pub fn monitor_info() -> Vec<MonitorInfo> {
    with_conn(|conn, screen_num| {
        let root = conn.setup().roots[screen_num].root;
        use x11rb::protocol::randr::ConnectionExt as _;
        if conn
            .randr_query_version(1, 5)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
        {
            if let Some(res) = conn
                .randr_get_screen_resources_current(root)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                let mut out = Vec::new();
                for crtc in res.crtcs {
                    if let Some(info) = conn
                        .randr_get_crtc_info(crtc, 0)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    {
                        if info.mode == 0 || info.width == 0 || info.height == 0 {
                            continue;
                        }
                        out.push(MonitorInfo {
                            x: info.x as i32,
                            y: info.y as i32,
                            width: info.width as u32,
                            height: info.height as u32,
                            scale_factor: 1.0,
                        });
                    }
                }
                if !out.is_empty() {
                    return Some(out);
                }
            }
        }
        let screen = &conn.setup().roots[screen_num];
        Some(vec![MonitorInfo {
            x: 0,
            y: 0,
            width: screen.width_in_pixels as u32,
            height: screen.height_in_pixels as u32,
            scale_factor: 1.0,
        }])
    })
    .unwrap_or_else(|| {
        vec![MonitorInfo {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::compute_centered_origin;

    #[test]
    fn centered_origin_stays_inside_work_area() {
        let (x, y) = compute_centered_origin(100, 50, 1100, 850, 200, 100);
        assert_eq!((x, y), (500, 400));
    }
}
