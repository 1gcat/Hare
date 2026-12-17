use async_trait::async_trait;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::window::WindowManager;
use std::process::Command;
use tracing::warn;

/// 尽力用 wmctrl / xdotool 激活窗口；不可用时返回 false。
pub struct LinuxWindowManager;

impl Default for LinuxWindowManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxWindowManager {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl WindowManager for LinuxWindowManager {
    async fn activate_window_by_process(&self, process_name: &str) -> Result<bool, HostApiError> {
        // xdotool: search --class
        let ok = Command::new("xdotool")
            .args(["search", "--class", process_name, "windowactivate"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            warn!("无法按进程名激活窗口: {process_name}");
        }
        Ok(ok)
    }

    async fn activate_window_by_title(&self, title: &str) -> Result<bool, HostApiError> {
        let ok = Command::new("wmctrl")
            .args(["-a", title])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            || Command::new("xdotool")
                .args(["search", "--name", title, "windowactivate"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        Ok(ok)
    }

    async fn activate_window_by_pid(&self, pid: u32) -> Result<bool, HostApiError> {
        let ok = Command::new("xdotool")
            .args(["search", "--pid", &pid.to_string(), "windowactivate"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        Ok(ok)
    }

    /// 检测当前前台窗口是否处于全屏状态；Linux 平台默认返回 `false`（不拦截唤醒）。
    fn is_foreground_fullscreen(&self) -> bool {
        false
    }
}
