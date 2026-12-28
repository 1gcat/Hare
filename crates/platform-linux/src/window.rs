use async_trait::async_trait;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::window::WindowManager;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command as TokioCommand;
use tokio::time::timeout;
use tracing::warn;

/// 窗口激活外部命令（`xdotool`/`wmctrl`）单次调用超时上限。
const WINDOW_CMD_TIMEOUT: Duration = Duration::from_secs(3);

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

/// 异步执行窗口激活辅助命令（如 `xdotool`/`wmctrl`），带超时保护避免阻塞 Tokio 工作线程。
/// 参数：`program` - 可执行程序名；`args` - 传递给命令的参数列表。
/// 返回：命令在超时内以退出码 0 结束时返回 `true`，否则返回 `false`。
async fn run_window_cmd(program: &str, args: &[&str]) -> bool {
    let mut cmd = TokioCommand::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    matches!(
        timeout(WINDOW_CMD_TIMEOUT, cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

#[async_trait]
impl WindowManager for LinuxWindowManager {
    async fn activate_window_by_process(&self, process_name: &str) -> Result<bool, HostApiError> {
        // xdotool: search --class
        let ok = run_window_cmd(
            "xdotool",
            &["search", "--class", process_name, "windowactivate"],
        )
        .await;
        if !ok {
            warn!("无法按进程名激活窗口: {process_name}");
        }
        Ok(ok)
    }

    async fn activate_window_by_title(&self, title: &str) -> Result<bool, HostApiError> {
        let ok = run_window_cmd("wmctrl", &["-a", title]).await
            || run_window_cmd("xdotool", &["search", "--name", title, "windowactivate"]).await;
        Ok(ok)
    }

    async fn activate_window_by_pid(&self, pid: u32) -> Result<bool, HostApiError> {
        let pid_str = pid.to_string();
        let ok = run_window_cmd("xdotool", &["search", "--pid", &pid_str, "windowactivate"]).await;
        Ok(ok)
    }

    /// 检测当前前台窗口是否处于全屏状态；Linux 平台默认返回 `false`（不拦截唤醒）。
    fn is_foreground_fullscreen(&self) -> bool {
        false
    }
}
