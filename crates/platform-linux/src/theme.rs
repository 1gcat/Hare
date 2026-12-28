use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::{Theme, ThemeProvider};
use tracing::{info, warn};

/// `gsettings monitor` 异常退出后的初始重连退避时长。
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
/// `gsettings monitor` 指数退避重连上限时长。
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(60);
/// 监控子进程连续存活超过该时长即视为稳定会话，退出后重置退避。
const STABLE_SESSION_THRESHOLD: Duration = Duration::from_secs(30);

/// Linux 系统主题提供器：读取 gsettings / 环境变量。
#[derive(Default)]
pub struct LinuxThemeProvider;

impl ThemeProvider for LinuxThemeProvider {
    fn current_system_theme(&self) -> Result<Theme, HostApiError> {
        if let Some(theme) = read_gsettings_color_scheme() {
            return Ok(theme);
        }
        if let Ok(v) = std::env::var("GTK_THEME")
            && v.to_ascii_lowercase().contains("dark")
        {
            return Ok(Theme::Dark);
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

/// 解析 `gsettings get` 或 `gsettings monitor` 输出的 `color-scheme` 文本。
/// 参数：`text` - `gsettings` 输出内容（如 `'prefer-dark'` 或 `color-scheme: 'default'`）。
/// 返回：识别出深色/浅色时返回 `Some(Theme)`，否则返回 `None`。
fn parse_gsettings_color_scheme(text: &str) -> Option<Theme> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("dark") {
        Some(Theme::Dark)
    } else if lower.contains("default") || lower.contains("prefer-light") || lower.contains("light")
    {
        Some(Theme::Light)
    } else {
        None
    }
}

/// 计算下一次指数退避时长（翻倍并钳制到 `MAX_RECONNECT_BACKOFF`）。
/// 参数：`current` - 当前退避时长。
/// 返回：下一次重连前的退避等待时长。
fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_RECONNECT_BACKOFF)
}

/// 一次性读取 `gsettings get org.gnome.desktop.interface color-scheme`。
/// 参数：无。
/// 返回：成功解析返回 `Some(Theme)`；命令不可用或退出非零返回 `None`。
fn read_gsettings_color_scheme() -> Option<Theme> {
    let output = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_gsettings_color_scheme(&text)
}

/// 启动系统主题变化监控（事件驱动 `gsettings monitor`；无 `gsettings` 时安静退出，
/// 瞬时断连时按指数退避重连，避免周期性 fork 轮询）。
/// 参数：`callback` - 主题发生变化时触发的回调函数。
/// 返回：后台监听线程启动成功返回 `Ok(())`，线程创建失败返回错误信息。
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
                    let mut backoff = INITIAL_RECONNECT_BACKOFF;
                    loop {
                        let started_at = Instant::now();
                        let mut child = match Command::new("gsettings")
                            .args(["monitor", "org.gnome.desktop.interface", "color-scheme"])
                            .stdin(Stdio::null())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null())
                            .spawn()
                        {
                            Ok(c) => c,
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                info!("未找到 gsettings，Linux 系统主题事件监听已退出");
                                break;
                            }
                            Err(err) => {
                                warn!("启动 gsettings monitor 失败: {err}，{backoff:?} 后重连");
                                std::thread::sleep(backoff);
                                backoff = next_backoff(backoff);
                                continue;
                            }
                        };

                        if let Some(stdout) = child.stdout.take() {
                            let mut reader = BufReader::new(stdout);
                            let mut line = String::new();
                            loop {
                                line.clear();
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        if let Some(now) = parse_gsettings_color_scheme(&line)
                                            && now != last
                                        {
                                            info!("系统主题变化: {:?} -> {:?}", last, now);
                                            last = now;
                                            cb(now);
                                        }
                                    }
                                    Err(err) => {
                                        warn!("读取 gsettings monitor 输出失败: {err}");
                                        break;
                                    }
                                }
                            }
                        }

                        // 回收子进程，防止异常退出后残留僵尸进程。
                        let status = match child.try_wait() {
                            Ok(Some(status)) => Ok(status),
                            Ok(None) | Err(_) => {
                                let _ = child.kill();
                                child.wait()
                            }
                        };

                        if started_at.elapsed() >= STABLE_SESSION_THRESHOLD {
                            backoff = INITIAL_RECONNECT_BACKOFF;
                        }
                        match status {
                            Ok(s) => {
                                warn!("gsettings monitor 已退出（status={s}），{backoff:?} 后重连");
                            }
                            Err(err) => {
                                warn!("等待 gsettings monitor 退出失败: {err}，{backoff:?} 后重连");
                            }
                        }

                        std::thread::sleep(backoff);
                        backoff = next_backoff(backoff);

                        // 重连前同步一次当前值，避免断连窗口期间遗漏切换事件。
                        if let Some(now) = read_gsettings_color_scheme()
                            && now != last
                        {
                            info!("系统主题变化（重连同步）: {:?} -> {:?}", last, now);
                            last = now;
                            cb(now);
                        }
                    }
                })
                .map(|_| {
                    info!("Linux 系统主题监听已启动（gsettings monitor）");
                })
                .map_err(|e| {
                    warn!("启动主题监听失败: {e}");
                    e.to_string()
                })
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_gsettings_color_scheme_handles_get_and_monitor_formats() {
        assert_eq!(
            parse_gsettings_color_scheme("'prefer-dark'\n"),
            Some(Theme::Dark)
        );
        assert_eq!(
            parse_gsettings_color_scheme("color-scheme: 'prefer-dark'\n"),
            Some(Theme::Dark)
        );
        assert_eq!(
            parse_gsettings_color_scheme("color-scheme: 'default'\n"),
            Some(Theme::Light)
        );
        assert_eq!(
            parse_gsettings_color_scheme("'prefer-light'"),
            Some(Theme::Light)
        );
        assert_eq!(parse_gsettings_color_scheme("unknown-value"), None);
    }

    #[test]
    fn next_backoff_doubles_and_caps_at_max() {
        assert_eq!(next_backoff(Duration::from_secs(2)), Duration::from_secs(4));
        assert_eq!(next_backoff(Duration::from_secs(40)), MAX_RECONNECT_BACKOFF);
        assert_eq!(next_backoff(MAX_RECONNECT_BACKOFF), MAX_RECONNECT_BACKOFF);
    }
}
