use async_trait::async_trait;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::autostart::AutoStartManager;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use tracing::info;

const DESKTOP_NAME: &str = "hare.desktop";

/// Linux 自启动：写入 `~/.config/autostart/hare.desktop`。
pub struct LinuxAutoStartManager;

impl Default for LinuxAutoStartManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxAutoStartManager {
    pub fn new() -> Self {
        Self
    }

    fn autostart_dir() -> Result<PathBuf, HostApiError> {
        let dir = dirs::config_dir()
            .ok_or_else(|| HostApiError::AutoStartFailed {
                reason: "无法解析 XDG_CONFIG_HOME".into(),
            })?
            .join("autostart");
        fs::create_dir_all(&dir).map_err(|e| HostApiError::AutoStartFailed {
            reason: format!("创建 autostart 目录失败: {e}"),
        })?;
        Ok(dir)
    }

    fn desktop_path(_task_name: &str) -> Result<PathBuf, HostApiError> {
        Ok(Self::autostart_dir()?.join(DESKTOP_NAME))
    }
}

#[async_trait]
impl AutoStartManager for LinuxAutoStartManager {
    async fn enable(&self, task_name: &str, exe_path: &str) -> Result<(), HostApiError> {
        let path = Self::desktop_path(task_name)?;
        let name = if task_name.is_empty() {
            "Hare"
        } else {
            task_name
        };
        let escaped = exe_path.replace('\\', "\\\\").replace('"', "\\\"");
        let content = format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=\"{escaped}\"\nX-GNOME-Autostart-enabled=true\nHidden=false\nNoDisplay=false\n"
        );
        let mut f = fs::File::create(&path).map_err(|e| HostApiError::AutoStartFailed {
            reason: format!("写入 {path:?} 失败: {e}"),
        })?;
        f.write_all(content.as_bytes())
            .map_err(|e| HostApiError::AutoStartFailed {
                reason: e.to_string(),
            })?;
        info!("已启用 Linux 自启动: {}", path.display());
        Ok(())
    }

    async fn disable(&self, task_name: &str) -> Result<(), HostApiError> {
        let path = Self::desktop_path(task_name)?;
        if path.exists() {
            fs::remove_file(&path).map_err(|e| HostApiError::AutoStartFailed {
                reason: format!("删除 {path:?} 失败: {e}"),
            })?;
            info!("已禁用 Linux 自启动");
        }
        Ok(())
    }

    async fn is_enabled(&self, task_name: &str) -> Result<bool, HostApiError> {
        Ok(Self::desktop_path(task_name)?.exists())
    }

    fn default_task_name(&self) -> String {
        "Hare".to_string()
    }
}
