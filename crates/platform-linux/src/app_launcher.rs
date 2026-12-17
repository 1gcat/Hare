use async_trait::async_trait;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::app::AppLauncher;
use std::process::Command;
use tracing::info;

/// 通过 gtk-launch / gio / desktop 文件启动应用。
pub struct LinuxAppLauncher;

impl Default for LinuxAppLauncher {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxAppLauncher {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl AppLauncher for LinuxAppLauncher {
    async fn launch_app(&self, app_id: &str, args: Option<&[String]>) -> Result<u32, HostApiError> {
        // app_id 通常是 desktop id（无 .desktop 后缀）或完整路径
        let desktop_id = if app_id.ends_with(".desktop") {
            app_id.to_string()
        } else {
            format!("{app_id}.desktop")
        };

        // 优先 gtk-launch
        let mut cmd = if which("gtk-launch") {
            let mut c = Command::new("gtk-launch");
            c.arg(&desktop_id);
            if let Some(args) = args {
                c.args(args);
            }
            c
        } else if which("gio") {
            let mut c = Command::new("gio");
            c.args(["launch", &desktop_id]);
            if let Some(args) = args {
                c.args(args);
            }
            c
        } else if std::path::Path::new(app_id).exists() {
            let mut c = Command::new(app_id);
            if let Some(args) = args {
                c.args(args);
            }
            c
        } else {
            return Err(HostApiError::AppLaunchFailed {
                app_id: app_id.to_string(),
                reason: "未找到 gtk-launch/gio，且 app_id 不是可执行路径".into(),
            });
        };

        let child = cmd.spawn().map_err(|e| HostApiError::AppLaunchFailed {
            app_id: app_id.to_string(),
            reason: e.to_string(),
        })?;
        let pid = child.id();
        info!("已启动应用 {app_id} (pid={pid})");
        Ok(pid)
    }
}

fn which(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {name} >/dev/null 2>&1"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
