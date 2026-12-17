use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::window::{
    MonitorInfo, PositionRequest, WindowPosition, WindowPositioner,
};

/// Linux 窗口定位：与 Windows 相同的几何策略；follow_mouse 无光标信息时回退主屏。
pub struct LinuxWindowPositioner;

impl Default for LinuxWindowPositioner {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxWindowPositioner {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl WindowPositioner for LinuxWindowPositioner {
    async fn compute_position(
        &self,
        request: PositionRequest,
    ) -> Result<WindowPosition, HostApiError> {
        if request.monitors.is_empty() {
            return Err(HostApiError::WindowOperationFailed {
                detail: "没有可用的显示器".to_string(),
            });
        }
        let primary = primary_monitor(&request.monitors);

        if request.enable_drag_window {
            if let Some(saved) = request.saved_position {
                if is_position_valid(&saved, &request.monitors) {
                    return Ok(saved);
                }
            }
            return Ok(calculate_centered_position(
                primary,
                request.window_width,
                request.vertical_position_ratio,
            ));
        }

        if request.follow_mouse {
            return Ok(calculate_centered_position(
                primary,
                request.window_width,
                request.vertical_position_ratio,
            ));
        }

        Ok(calculate_centered_position(
            primary,
            request.window_width,
            request.vertical_position_ratio,
        ))
    }
}

fn primary_monitor(monitors: &[MonitorInfo]) -> &MonitorInfo {
    monitors
        .iter()
        .find(|m| m.x == 0 && m.y == 0)
        .unwrap_or(&monitors[0])
}

fn is_position_valid(pos: &WindowPosition, monitors: &[MonitorInfo]) -> bool {
    monitors.iter().any(|m| {
        pos.x >= m.x
            && pos.y >= m.y
            && pos.x < m.x + m.width as i32
            && pos.y < m.y + m.height as i32
    })
}

fn calculate_centered_position(
    monitor: &MonitorInfo,
    window_width: i32,
    vertical_ratio: f64,
) -> WindowPosition {
    let phys_width = (window_width as f64 * monitor.scale_factor) as i32;
    let x = monitor.x + (monitor.width as i32 - phys_width) / 2;
    let y = monitor.y + (monitor.height as f64 * vertical_ratio) as i32;
    WindowPosition {
        x: x.max(monitor.x),
        y: y.max(monitor.y),
    }
}
