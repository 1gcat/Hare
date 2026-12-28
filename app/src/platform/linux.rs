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
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::xproto::{self, ConnectionExt as _, EventMask, StackMode};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

static WAYLAND_WARNED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// 线程级 X11 短路连接缓存，保证 60fps 客户端拖动平滑且避免递归调用 `BorrowMutError`。
    static X11_CONN: RefCell<Option<(RustConnection, usize)>> = const { RefCell::new(None) };
}

/// 将 `x11rb` 回复结果区分为传输连接错误与协议层逻辑未命中（如 `BadWindow`）。
/// 参数：res - X11 请求的 `reply()` 结果。
/// 返回：成功为 `Ok(Some(T))`；协议错误（连接仍健康）为 `Ok(None)`；连接断开等传输故障为 `Err(ConnectionError)`。
fn split_reply_error<T>(res: Result<T, ReplyError>) -> Result<Option<T>, ConnectionError> {
    match res {
        Ok(value) => Ok(Some(value)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(ReplyError::ConnectionError(err)) => Err(err),
    }
}

/// 复用当前线程缓存的 X11 连接执行请求；仅在底层传输连接错误时重建并重试一次，
/// 逻辑未命中（`Ok(None)`）直接归还健康连接，避免无谓拆建 X11 套接字。
/// 参数：f - 使用连接与默认屏幕索引执行 X11 请求的回调。
/// 返回：请求命中时返回 `Some(T)`；逻辑未命中或连接失败时返回 `None`。
fn with_conn<T>(
    mut f: impl FnMut(&RustConnection, usize) -> Result<Option<T>, ConnectionError>,
) -> Option<T> {
    let cached = X11_CONN.with(|slot| slot.borrow_mut().take());
    if let Some((conn, screen)) = cached {
        match f(&conn, screen) {
            Ok(res) => {
                X11_CONN.with(|slot| *slot.borrow_mut() = Some((conn, screen)));
                return res;
            }
            Err(_) => {
                // 仅在传输连接失效时丢弃旧连接并尝试重连一次。
            }
        }
    }
    let (conn, screen) = RustConnection::connect(None).ok()?;
    match f(&conn, screen) {
        Ok(res) => {
            X11_CONN.with(|slot| *slot.borrow_mut() = Some((conn, screen)));
            res
        }
        Err(_) => None,
    }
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
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return Ok(None);
        };
        let cookie = conn.query_pointer(screen.root)?;
        let Some(pointer) = split_reply_error(cookie.reply())? else {
            return Ok(None);
        };
        Ok(Some((i32::from(pointer.root_x), i32::from(pointer.root_y))))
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

/// 检测当前 Linux 窗口后端是否具备逐像素 Alpha 透明合成能力。
///
/// - Wayland：合成器原生支持透明合成，返回 `true`；
/// - X11：查询 EWMH `_NET_WM_CM_S{screen}` selection owner，存在合成器时返回 `true`，
///   无合成器或查询失败时保守回退 `false`（由调用方自动降级为 `0px` 方角避免黑角）。
///
/// 参数：window - 当前 GPUI 窗口。
/// 返回：具备透明合成能力返回 `true`，否则返回 `false`。
pub fn supports_transparent_compositing(window: &gpui_kit::Window) -> bool {
    match window_backend(window) {
        Some(LinuxWindowBackend::Wayland) => true,
        Some(LinuxWindowBackend::X11 { .. }) => has_x11_compositor(),
        None => false,
    }
}

/// 通过 EWMH `_NET_WM_CM_S{screen}` 检测当前 X11 屏幕是否存在运行中的窗口合成器。
/// 返回：存在合成器 selection owner 时返回 `true`，否则返回 `false`。
fn has_x11_compositor() -> bool {
    with_conn(|conn, screen_num| {
        let atom_name = format!("_NET_WM_CM_S{screen_num}");
        let Some(atom) = split_reply_error(conn.intern_atom(false, atom_name.as_bytes())?.reply())?
        else {
            return Ok(None);
        };
        let Some(owner) = split_reply_error(conn.get_selection_owner(atom.atom)?.reply())? else {
            return Ok(None);
        };
        Ok(Some(owner.owner != 0))
    })
    .unwrap_or(false)
}

fn xid(hwnd: isize) -> Option<u32> {
    if hwnd <= 0 { None } else { Some(hwnd as u32) }
}

pub fn configure_launcher(hwnd: isize) {
    let Some(window) = xid(hwnd) else { return };
    let _ = with_conn(|conn, screen_num| {
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return Ok(None);
        };
        let Some(atom_state) =
            split_reply_error(conn.intern_atom(false, b"_NET_WM_STATE")?.reply())?
        else {
            return Ok(None);
        };
        let Some(atom_above) =
            split_reply_error(conn.intern_atom(false, b"_NET_WM_STATE_ABOVE")?.reply())?
        else {
            return Ok(None);
        };
        let Some(atom_skip) = split_reply_error(
            conn.intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR")?
                .reply(),
        )?
        else {
            return Ok(None);
        };
        use x11rb::protocol::xproto::{ClientMessageData, ClientMessageEvent};
        let data = ClientMessageData::from([1u32, atom_above.atom, atom_skip.atom, 0, 0]);
        let event = ClientMessageEvent::new(32, window, atom_state.atom, data);
        conn.send_event(
            false,
            screen.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )?;
        conn.flush()?;
        Ok(Some(()))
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
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return Ok(None);
        };
        let root = screen.root;
        // Map 与后续操作分开 flush：configure/focus 失败时也不能丢掉 MapWindow。
        conn.map_window(window)?;
        conn.flush()?;
        let _ = conn.configure_window(
            window,
            &xproto::ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        // 普通 WM 托管窗口（如设置窗）需经 _NET_ACTIVE_WINDOW 请求窗口管理器置前并授予输入焦点。
        if let Ok(cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW")
            && let Ok(reply) = cookie.reply()
        {
            let data = xproto::ClientMessageData::from([1u32, x11rb::CURRENT_TIME, 0, 0, 0]);
            let event = xproto::ClientMessageEvent::new(32, window, reply.atom, data);
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            );
        }
        // override-redirect 的 PopUp 不会吃 _NET_ACTIVE_WINDOW；必须 SetInputFocus，
        // 否则 Map 后马上失焦，SearchView::on_deactivated 会再次 Unmap。
        let _ = conn.set_input_focus(
            xproto::InputFocus::POINTER_ROOT,
            window,
            x11rb::CURRENT_TIME,
        );
        let _ = conn.flush();
        Ok(Some(()))
    })
    .is_some();
    if !ok {
        tracing::warn!(hwnd, "show_window: X11 连接或 MapWindow 失败");
    }
}

pub fn set_window_title(hwnd: isize, title: &str) {
    let Some(window) = xid(hwnd) else { return };
    let _ = with_conn(|conn, _| {
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_NAME,
            xproto::AtomEnum::STRING,
            title.as_bytes(),
        )?;
        if let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_NAME")
            && let Ok(reply) = cookie.reply()
            && let Ok(utf8) = conn.intern_atom(false, b"UTF8_STRING")
            && let Ok(utf8_reply) = utf8.reply()
        {
            let _ = conn.change_property8(
                xproto::PropMode::REPLACE,
                window,
                reply.atom,
                utf8_reply.atom,
                title.as_bytes(),
            );
        }
        conn.flush()?;
        Ok(Some(()))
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
        conn.unmap_window(window)?;
        conn.flush()?;
        Ok(Some(()))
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
        let cookie = conn.get_window_attributes(window)?;
        let Some(attrs) = split_reply_error(cookie.reply())? else {
            return Ok(None);
        };
        Ok(Some(attrs.map_state == xproto::MapState::VIEWABLE))
    })
    .unwrap_or(false)
}

pub fn set_window_position(hwnd: isize, x: i32, y: i32) {
    let Some(window) = xid(hwnd) else { return };
    let _ = with_conn(|conn, _| {
        conn.configure_window(window, &xproto::ConfigureWindowAux::new().x(x).y(y))?;
        conn.flush()?;
        Ok(Some(()))
    });
}

pub fn window_position(hwnd: isize) -> Option<(i32, i32)> {
    let window = xid(hwnd)?;
    with_conn(|conn, screen_num| {
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return Ok(None);
        };
        let cookie = conn.translate_coordinates(window, screen.root, 0, 0)?;
        let Some(translated) = split_reply_error(cookie.reply())? else {
            return Ok(None);
        };
        Ok(Some((
            i32::from(translated.dst_x),
            i32::from(translated.dst_y),
        )))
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
        let cookie = conn.get_geometry(window)?;
        let Some(geom) = split_reply_error(cookie.reply())? else {
            return Ok(None);
        };
        let (x, y) = compute_centered_origin(
            mon.x,
            mon.y,
            mon.x + mon.width as i32,
            mon.y + mon.height as i32,
            geom.width as i32,
            geom.height as i32,
        );
        conn.configure_window(window, &xproto::ConfigureWindowAux::new().x(x).y(y))?;
        conn.flush()?;
        Ok(Some(()))
    });
}

pub fn window_monitor_info(hwnd: isize) -> Option<MonitorInfo> {
    let window = xid(hwnd)?;
    with_conn(|conn, screen_num| {
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return Ok(None);
        };
        let cookie = conn.translate_coordinates(window, screen.root, 0, 0)?;
        let Some(translated) = split_reply_error(cookie.reply())? else {
            return Ok(None);
        };
        let monitors = monitor_info_with_conn(conn, screen_num)?;
        Ok(select_monitor_for_point(
            monitors,
            i32::from(translated.dst_x),
            i32::from(translated.dst_y),
        ))
    })
}

pub fn cursor_monitor_info() -> Option<MonitorInfo> {
    with_conn(|conn, screen_num| {
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return Ok(None);
        };
        let cookie = conn.query_pointer(screen.root)?;
        let Some(pointer) = split_reply_error(cookie.reply())? else {
            return Ok(None);
        };
        let x = i32::from(pointer.root_x);
        let y = i32::from(pointer.root_y);
        let monitors = monitor_info_with_conn(conn, screen_num)?;
        Ok(select_monitor_for_point(monitors, x, y))
    })
}

pub fn primary_monitor_info() -> Option<MonitorInfo> {
    let monitors = monitor_info();
    select_primary_monitor(monitors)
}

pub fn monitor_info() -> Vec<MonitorInfo> {
    with_conn(|conn, screen_num| {
        let monitors = monitor_info_with_conn(conn, screen_num)?;
        Ok((!monitors.is_empty()).then_some(monitors))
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

/// 复用已建立的 X11 连接枚举全部显示器信息（优先 RandR，未启用或无输出时回退到屏幕尺寸）。
/// 参数：conn - 已连接的 X11 客户端；screen_num - 默认屏幕索引。
/// 返回：显示器信息列表；仅底层连接断开时返回 `Err(ConnectionError)`。
fn monitor_info_with_conn(
    conn: &RustConnection,
    screen_num: usize,
) -> Result<Vec<MonitorInfo>, ConnectionError> {
    use x11rb::protocol::randr::ConnectionExt as _;

    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return Ok(Vec::new());
    };
    let root = screen.root;
    match conn.randr_query_version(1, 5) {
        Ok(cookie) => {
            if split_reply_error(cookie.reply())?.is_some()
                && let Some(res) =
                    split_reply_error(conn.randr_get_screen_resources_current(root)?.reply())?
            {
                let mut out = Vec::new();
                for crtc in res.crtcs {
                    if let Some(info) =
                        split_reply_error(conn.randr_get_crtc_info(crtc, 0)?.reply())?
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
                    return Ok(out);
                }
            }
        }
        Err(ConnectionError::UnsupportedExtension) => {}
        Err(err) => return Err(err),
    }
    Ok(vec![MonitorInfo {
        x: 0,
        y: 0,
        width: screen.width_in_pixels as u32,
        height: screen.height_in_pixels as u32,
        scale_factor: 1.0,
    }])
}

/// 从显示器列表中选取主显示器（优先位于原点 `(0, 0)` 的显示器，否则回落首项）。
/// 参数：monitors - 已枚举的显示器列表。
/// 返回：主显示器信息；列表为空时返回 `None`。
fn select_primary_monitor(monitors: Vec<MonitorInfo>) -> Option<MonitorInfo> {
    monitors
        .iter()
        .find(|m| m.x == 0 && m.y == 0)
        .cloned()
        .or_else(|| monitors.into_iter().next())
}

/// 从显示器列表中查找包含目标坐标的显示器，未命中时回落主显示器。
/// 参数：monitors - 已枚举的显示器列表；x/y - 目标全局物理坐标。
/// 返回：命中的显示器或主显示器；列表为空时返回 `None`。
fn select_monitor_for_point(monitors: Vec<MonitorInfo>, x: i32, y: i32) -> Option<MonitorInfo> {
    monitors
        .iter()
        .find(|m| x >= m.x && y >= m.y && x < m.x + m.width as i32 && y < m.y + m.height as i32)
        .cloned()
        .or_else(|| select_primary_monitor(monitors))
}

#[cfg(test)]
mod tests {
    use hare_plugin_api::services::window::MonitorInfo;

    use super::{compute_centered_origin, select_monitor_for_point, select_primary_monitor};

    #[test]
    fn centered_origin_stays_inside_work_area() {
        let (x, y) = compute_centered_origin(100, 50, 1100, 850, 200, 100);
        assert_eq!((x, y), (500, 400));
    }

    #[test]
    fn monitor_selection_handles_non_origin_primary_and_point_lookup() {
        let offset_monitors = vec![
            MonitorInfo {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor: 1.0,
            },
            MonitorInfo {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
            },
        ];
        // 无 (0, 0) 显示器时应单次扫描回落首个显示器。
        let primary = select_primary_monitor(offset_monitors.clone()).expect("fallback primary");
        assert_eq!((primary.x, primary.width), (1920, 2560));

        // 命中副屏坐标。
        let hit = select_monitor_for_point(offset_monitors.clone(), -500, 500).expect("hit left");
        assert_eq!(hit.x, -1920);

        // 越界坐标回落主屏。
        let miss = select_monitor_for_point(offset_monitors, 9999, 9999).expect("fallback");
        assert_eq!(miss.x, 1920);
        assert!(select_primary_monitor(Vec::new()).is_none());
    }
}
