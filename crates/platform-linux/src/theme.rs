use std::sync::{Arc, OnceLock};

use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::{Theme, ThemeProvider};
use tracing::{info, warn};

/// Linux 系统主题提供器：读取 gsettings / 环境变量。
#[derive(Default)]
pub struct LinuxThemeProvider;

impl ThemeProvider for LinuxThemeProvider {
    fn current_system_theme(&self) -> Result<Theme, HostApiError> {
        if let Some(theme) = read_gsettings_color_scheme() {
            return Ok(theme);
        }
        if let Ok(v) = std::env::var("GTK_THEME") {
            if v.to_ascii_lowercase().contains("dark") {
                return Ok(Theme::Dark);
            }
        }
        if let Ok(v) = std::env::var("HARE_FORCE_THEME") {
            return Ok(if v.eq_ignore_ascii_case("dark") {
                Theme::Dark
            } else {
                Theme::Light
            });
        }
        Ok(Theme::Light)
    }
}

fn read_gsettings_color_scheme() -> Option<Theme> {
    let output = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    if s.contains("dark") {
        Some(Theme::Dark)
    } else if s.contains("default") || s.contains("prefer-light") || s.contains("light") {
        Some(Theme::Light)
    } else {
        None
    }
}

/// 启动系统主题变化监控（轮询 gsettings；无桌面时安静失败）。
pub fn start_system_theme_monitor(
    callback: impl Fn(Theme) + Send + Sync + 'static,
) -> Result<(), String> {
    static STATE: OnceLock<Result<(), String>> = OnceLock::new();
    STATE
        .get_or_init(|| {
            let cb: Arc<dyn Fn(Theme) + Send + Sync> = Arc::new(callback);
            let provider = LinuxThemeProvider;
            let initial = provider.current_system_theme().unwrap_or(Theme::Light);
            std::thread::Builder::new()
                .name("hare-theme-monitor".into())
                .spawn(move || {
                    let mut last = initial;
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        let now = provider.current_system_theme().unwrap_or(last);
                        if now != last {
                            info!("系统主题变化: {:?} -> {:?}", last, now);
                            last = now;
                            cb(now);
                        }
                    }
                })
                .map(|_| {
                    info!("Linux 系统主题监听已启动（gsettings 轮询）");
                })
                .map_err(|e| {
                    warn!("启动主题监听失败: {e}");
                    e.to_string()
                })
        })
        .clone()
}
