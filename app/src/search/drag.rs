//! 搜索窗拖拽定位、失焦保护裁决与窗口坐标防抖持久化。

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{Context, MouseButton, MouseMoveEvent, MouseUpEvent, Window};
use hare_core::core::host::Host as _;
use hare_core::kernel;
use hare_core::runtime;
use hare_core::state::app_state::AppState;

use crate::host::GpuiHost;
use crate::platform;

use super::view::SearchView;

/// 搜索框空输入拖动触发阈值（逻辑像素）。
const DRAG_THRESHOLD_PX: f32 = 4.0;

/// Linux X11 客户端指针跟踪拖动快照（仅限搜索窗模块使用）。
///
/// X11 下搜索窗为 `override_redirect` 弹窗，窗口管理器忽略 `_NET_WM_MOVERESIZE`；
/// 通过记录进入拖动瞬间的指针全局根坐标与窗口物理坐标，在 `MouseMove` 中按根坐标增量平移窗口。
pub(super) struct X11DragState {
    /// 搜索主窗口 X11 句柄（`platform::window_hwnd` 返回值）。
    hwnd: isize,
    /// 进入拖动瞬间指针的 X11 全局物理根坐标 `(x, y)`。
    start_cursor: (i32, i32),
    /// 进入拖动瞬间窗口的物理左上角坐标 `(x, y)`。
    start_window: (i32, i32),
    /// 本次拖动是否实际移动过窗口，用于松手时决定是否异步持久化坐标。
    moved: bool,
}

/// 搜索窗失焦事件与拖窗状态的判定结果（仅限本模块与 `SearchView::on_deactivated` 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeactivateDragAction {
    /// 正处于有效拖动或宿主失焦抑制窗口内，忽略本次失焦隐藏。
    Ignore,
    /// 允许隐藏搜索窗；`disarm_drag_guard` 为 `true` 时需顺带清除已结束拖窗遗留的保护窗口。
    Hide {
        /// 是否同步解除拖窗期间武装的失焦抑制。
        disarm_drag_guard: bool,
    },
}

impl SearchView {
    /// 统一隐藏搜索主窗口并持久化拖拽坐标（先在可见态同步采集坐标，再隐藏并异步落盘）。
    /// 返回：无。
    pub(super) fn hide_main_window_and_persist_position(&self) {
        hide_main_window_and_persist_with(&self.state, &self.host, self.drag_enabled);
    }

    /// 清除所有进行中或待判定的拖窗状态；若此前正处于拖窗流程，同步解除失焦抑制。
    /// 返回：无。
    pub(super) fn cancel_drag_state(&mut self) {
        self.pending_drag_origin = None;
        self.os_drag_task = None;
        let x11_was_active = self.x11_drag.take().is_some();
        let os_was_active = std::mem::replace(&mut self.dragging, false);
        if x11_was_active || os_was_active {
            self.host.disarm_deactivate_guard();
        }
    }

    /// 判断当前是否需要窗口级未门控指针监听（X11 拖窗、4px 起手阈值待判定或 OS 拖窗收尾）。
    /// 返回：存在任一进行中或待判定拖窗状态时返回 `true`。
    pub(super) fn needs_drag_pointer_tracking(&self) -> bool {
        self.x11_drag.is_some() || self.pending_drag_origin.is_some() || self.dragging
    }

    /// 是否启用了窗口拖拽定位模式。
    pub(super) fn drag_window_enabled(&self) -> bool {
        self.drag_enabled
    }

    /// 启动搜索窗拖动：X11 走客户端物理根坐标跟踪；Windows/Wayland 先武装失焦保护再发起原生拖窗并跟踪结束态。
    /// 参数：window/cx - GPUI 窗口与视图上下文。
    /// 返回：无；未开启拖动或读取 X11 坐标失败时回落清除状态。
    pub(super) fn begin_window_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.drag_enabled {
            return;
        }
        self.pending_drag_origin = None;
        if platform::uses_client_drag(window) {
            let Some(hwnd) = platform::window_hwnd(window) else {
                return;
            };
            let Some(start_cursor) = platform::cursor_root_position() else {
                return;
            };
            let Some(start_window) = platform::window_position(hwnd) else {
                return;
            };
            self.dragging = false;
            self.os_drag_task = None;
            self.x11_drag = Some(X11DragState {
                hwnd,
                start_cursor,
                start_window,
                moved: false,
            });
        } else {
            self.dragging = true;
            self.host.arm_deactivate_guard(1500);
            platform::start_window_move(window);
            self.spawn_os_drag_watcher(window, cx);
        }
    }

    /// 启动 Windows 原生模态移动循环监视任务，捕获“原地松手/Esc 取消/长拖暂停”的真实退出时机。
    /// 参数：window/cx - GPUI 窗口与视图上下文。
    /// 返回：无；不支持模态状态查询的平台（Linux）不启动轮询任务。
    fn spawn_os_drag_watcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if platform::os_drag_active(window).is_none() {
            self.os_drag_task = None;
            return;
        }
        self.os_drag_task = Some(cx.spawn_in(window, async move |this, cx| {
            // 先让当前 WndProc 返回并允许消息泵进入 PostMessageW 投递的模态拖动循环。
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            loop {
                let still_moving = this
                    .update_in(cx, |this, window, _cx| {
                        if !this.dragging || this.x11_drag.is_some() {
                            return false;
                        }
                        match platform::os_drag_active(window) {
                            Some(true) => {
                                // 长距离/慢速拖动可能超过 1.5s，模态循环活跃期间持续维持保护。
                                this.host.arm_deactivate_guard(500);
                                true
                            }
                            Some(false) => {
                                this.finish_drag(Some(window));
                                false
                            }
                            None => false,
                        }
                    })
                    .unwrap_or(false);
                if !still_moving {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
            }
        }));
    }

    /// 处理鼠标移动：推进 X11 客户端拖动位移，或判定输入槽 4px 拖动阈值。
    /// 参数：event - 鼠标移动事件；window/cx - GPUI 窗口与视图上下文。
    /// 返回：本次移动已消费为拖窗过程时返回 `true`，提示外层停止事件继续传播。
    pub(super) fn handle_drag_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(drag) = self.x11_drag.as_mut() {
            if event.pressed_button != Some(MouseButton::Left) || !self.drag_enabled {
                self.finish_drag(Some(window));
                return false;
            }
            let Some(cur) = platform::cursor_root_position() else {
                return true;
            };
            let nx = drag.start_window.0 + (cur.0 - drag.start_cursor.0);
            let ny = drag.start_window.1 + (cur.1 - drag.start_cursor.1);
            if (nx, ny) != drag.start_window {
                drag.moved = true;
            }
            platform::set_window_position(drag.hwnd, nx, ny);
            return true;
        }
        if self.dragging
            && event.pressed_button != Some(MouseButton::Left)
            && platform::os_drag_active(window) != Some(true)
        {
            self.finish_drag(Some(window));
        }
        if let Some(origin) = self.pending_drag_origin {
            if event.pressed_button != Some(MouseButton::Left) || !self.drag_enabled {
                self.pending_drag_origin = None;
                return false;
            }
            let current = (f32::from(event.position.x), f32::from(event.position.y));
            if exceeds_drag_threshold(origin, current) {
                self.pending_drag_origin = None;
                self.begin_window_drag(window, cx);
                return true;
            }
        }
        false
    }

    /// 处理左键松开：结束待判定或进行中的拖动，按需解除失焦保护并保存坐标。
    /// 参数：_event - 鼠标抬起事件；window/_cx - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn handle_drag_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.finish_drag(Some(window));
    }

    /// 结束当前拖动状态：解除失焦抑制并按需异步保存最新坐标。
    /// 参数：window - 可选窗口引用；Windows 模态拖动仍在进行时不提前清空。
    /// 返回：无。
    fn finish_drag(&mut self, window: Option<&Window>) {
        if window.is_some_and(|w| platform::os_drag_active(w) == Some(true)) {
            return;
        }
        self.pending_drag_origin = None;
        let was_os_dragging = std::mem::replace(&mut self.dragging, false);
        self.os_drag_task = None;
        if let Some(drag) = self.x11_drag.take() {
            self.host.disarm_deactivate_guard();
            if drag.moved && self.drag_enabled {
                if let Some(pos) = platform::window_position(drag.hwnd) {
                    let state = self.state.clone();
                    runtime::spawn(async move {
                        kernel::persist_search_window_position(&state, pos).await;
                    });
                }
            }
        } else if was_os_dragging {
            self.host.disarm_deactivate_guard();
            if self.drag_enabled && self.host.is_main_window_visible() {
                if let Some(pos) = self.host.main_window_position() {
                    let state = self.state.clone();
                    runtime::spawn(async move {
                        kernel::persist_search_window_position(&state, pos).await;
                    });
                }
            }
        }
    }

    /// 窗口边界变更回调：开启拖动且窗口仍可见时，等待原生拖动稳定后按 250ms 去抖落盘物理坐标。
    /// 参数：window/cx - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn on_window_bounds_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.drag_enabled || !self.host.is_main_window_visible() {
            return;
        }
        let state = self.state.clone();
        let host = self.host.clone();
        self.bounds_save_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            loop {
                let still_dragging = this
                    .update_in(cx, |this, window, _cx| {
                        this.x11_drag.is_some() || platform::os_drag_active(window) == Some(true)
                    })
                    .unwrap_or(false);
                if !still_dragging {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(32))
                    .await;
            }
            let _ = this.update_in(cx, |this, _window, _cx| {
                if this.x11_drag.is_none() && std::mem::replace(&mut this.dragging, false) {
                    this.os_drag_task = None;
                    this.host.disarm_deactivate_guard();
                }
                if !this.drag_enabled || !this.host.is_main_window_visible() {
                    return;
                }
                if let Some(pos) = host.main_window_position() {
                    let state = state.clone();
                    runtime::spawn(async move {
                        kernel::persist_search_window_position(&state, pos).await;
                    });
                }
            });
        }));
    }
}

/// 隐藏搜索主窗口并在需要时异步落盘拖拽坐标（先采集后隐藏，消除隐藏与读坐标竞态）。
/// 参数：state - 应用全局状态；host - GPUI 宿主；capture_position - 是否需要先采集主窗口物理坐标。
/// 返回：无。
pub(super) fn hide_main_window_and_persist_with(
    state: &Arc<AppState>,
    host: &GpuiHost,
    capture_position: bool,
) {
    let pos = if capture_position {
        host.main_window_position()
    } else {
        None
    };
    host.hide_main_window();
    if let Some(pos) = pos {
        let state = state.clone();
        runtime::spawn(async move {
            kernel::persist_search_window_position(&state, pos).await;
        });
    }
}

/// 根据 X11 拖窗态、视图拖动态、OS 模态循环状态与宿主抑制计时决定失焦处理策略。
/// 参数：x11_dragging - X11 客户端增量拖窗是否进行中；view_dragging - 视图是否标记了 OS 拖窗态；
///       os_drag_active - 原生模态拖窗探测结果（Windows 为 `Some(bool)`，Linux 为 `None`）；
///       guard_active - 宿主 `should_ignore_deactivate()` 当前是否处于抑制期内。
/// 返回：本次失焦应忽略还是隐藏（含是否清除拖窗保护标志）。
pub(super) fn evaluate_deactivate_on_drag(
    x11_dragging: bool,
    view_dragging: bool,
    os_drag_active: Option<bool>,
    guard_active: bool,
) -> DeactivateDragAction {
    if x11_dragging || os_drag_active == Some(true) {
        return DeactivateDragAction::Ignore;
    }
    if view_dragging && os_drag_active == Some(false) {
        // Windows 模态移动已退出但鼠标抬起被 DefWindowProc 吞掉：解除拖窗遗留保护并正常隐藏。
        return DeactivateDragAction::Hide {
            disarm_drag_guard: true,
        };
    }
    if guard_active {
        return DeactivateDragAction::Ignore;
    }
    DeactivateDragAction::Hide {
        disarm_drag_guard: false,
    }
}

/// 判断指针相对按下原点是否达到启动搜索窗拖动的最小位移阈值（4px）。
/// 参数：origin - 左键按下时的窗口坐标；current - 当前指针窗口坐标。
/// 返回：欧氏距离 ≥ 4px 时返回 true。
fn exceeds_drag_threshold(origin: (f32, f32), current: (f32, f32)) -> bool {
    let dx = current.0 - origin.0;
    let dy = current.1 - origin.1;
    dx * dx + dy * dy >= DRAG_THRESHOLD_PX * DRAG_THRESHOLD_PX
}

/// 判断在 `search-bar-input-slot` 按下左键时是否应进入拖动候选或直接拖动流程。
/// 参数：drag_enabled - 是否启用窗口拖动；query - 当前搜索框查询文本；alt_held - 是否同时按住 Alt 键。
/// 返回：启用拖动且（查询为空或按住 Alt）时返回 true；非空查询普通左键返回 false 以保留拖选文本能力。
pub(super) fn should_arm_input_slot_drag(drag_enabled: bool, query: &str, alt_held: bool) -> bool {
    drag_enabled && (query.is_empty() || alt_held)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_bar_drag_threshold_and_input_guard_rules() {
        // 空输入：移动 3px 不触发，移动 4px 触发
        assert!(!exceeds_drag_threshold((10.0, 10.0), (13.0, 10.0)));
        assert!(exceeds_drag_threshold((10.0, 10.0), (14.0, 10.0)));
        // 非空输入：普通左键不启动阈值拖动（保留拖选文本），Alt+左键允许直接拖动
        assert!(!should_arm_input_slot_drag(true, "hello", false));
        assert!(should_arm_input_slot_drag(true, "", false));
        assert!(should_arm_input_slot_drag(true, "hello", true));
        assert!(!should_arm_input_slot_drag(false, "", true));
    }

    #[test]
    fn deactivate_on_drag_decision_covers_windows_x11_wayland_and_startup_guard() {
        // X11 客户端拖动进行中：忽略失焦
        assert_eq!(
            evaluate_deactivate_on_drag(true, false, None, false),
            DeactivateDragAction::Ignore
        );
        // Windows 模态移动循环进行中（不论通过 begin_window_drag 还是 HTCAPTION）：忽略失焦
        assert_eq!(
            evaluate_deactivate_on_drag(false, true, Some(true), false),
            DeactivateDragAction::Ignore
        );
        assert_eq!(
            evaluate_deactivate_on_drag(false, false, Some(true), false),
            DeactivateDragAction::Ignore
        );
        // Windows begin_window_drag 后已退出模态循环（含原地松手 / Esc 取消）：即使 1.5s 保护仍在也必须解除并允许隐藏
        assert_eq!(
            evaluate_deactivate_on_drag(false, true, Some(false), true),
            DeactivateDragAction::Hide {
                disarm_drag_guard: true,
            }
        );
        // Wayland 合成器拖动保护期内：忽略短暂失焦；超期后允许隐藏
        assert_eq!(
            evaluate_deactivate_on_drag(false, true, None, true),
            DeactivateDragAction::Ignore
        );
        assert_eq!(
            evaluate_deactivate_on_drag(false, true, None, false),
            DeactivateDragAction::Hide {
                disarm_drag_guard: false,
            }
        );
        // 非拖窗态遵循宿主启动期 600ms 保护
        assert_eq!(
            evaluate_deactivate_on_drag(false, false, Some(false), true),
            DeactivateDragAction::Ignore
        );
        assert_eq!(
            evaluate_deactivate_on_drag(false, false, Some(false), false),
            DeactivateDragAction::Hide {
                disarm_drag_guard: false,
            }
        );
    }
}
