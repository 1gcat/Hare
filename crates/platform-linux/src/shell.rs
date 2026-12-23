use async_trait::async_trait;
use hare_plugin_api::host::{HostApiError, OpenTarget};
use hare_plugin_api::services::shell::{CommandRunMode, InstallerLaunchResult, ShellExecutor};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::process::Command as TokioCommand;
use tokio::time::timeout;
use tracing::{debug, warn};
use url::Url;

/// `pkexec` 提权时保留的图形会话环境变量白名单。
const PKEXEC_GUI_ENV_VARS: [&str; 5] = [
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Linux Shell 执行器：xdg-open / D-Bus FileManager1 / pkexec / sudo -A / sh -c。
pub struct LinuxShellExecutor;

impl Default for LinuxShellExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxShellExecutor {
    pub fn new() -> Self {
        Self
    }
}

fn open_path(path: &str) -> Result<(), HostApiError> {
    open::that(path).map_err(|e| HostApiError::ShellOperationFailed {
        target: path.to_string(),
        reason: e.to_string(),
    })
}

/// 将本地文件路径转换为 `org.freedesktop.FileManager1.ShowItems` 所需的 GVariant `["file://..."]` 参数。
/// 参数：path - 目标文件路径（支持空格及非 ASCII 字符，相对路径会先拼接当前工作目录）。
/// 返回：构造成功的 GVariant 字符串数组字面量；无法转为合法 `file://` URL 时返回 `None`。
fn build_show_items_uris_arg(path: &Path) -> Option<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let file_url = Url::from_file_path(&abs).ok()?;
    Some(format!("[\"{}\"]", file_url.as_str()))
}

/// 尝试通过 D-Bus `org.freedesktop.FileManager1.ShowItems` 打开父目录并高亮选中目标文件。
/// 参数：path - 已确认存在的目标文件路径。
/// 返回：`gdbus` 在 1500ms 内成功返回 `0` 时返回 `true`，否则返回 `false`。
async fn try_show_items_dbus(path: &Path) -> bool {
    let Some(uris_arg) = build_show_items_uris_arg(path) else {
        return false;
    };
    let mut cmd = TokioCommand::new("gdbus");
    cmd.args([
        "call",
        "--session",
        "--dest",
        "org.freedesktop.FileManager1",
        "--object-path",
        "/org/freedesktop/FileManager1",
        "--method",
        "org.freedesktop.FileManager1.ShowItems",
        &uris_arg,
        "\"\"",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    match timeout(Duration::from_millis(1500), cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => true,
        Ok(Ok(output)) => {
            debug!(status = %output.status, "D-Bus ShowItems 返回非零状态，回退打开父目录");
            false
        }
        Ok(Err(err)) => {
            debug!(error = %err, "调用 gdbus ShowItems 失败，回退打开父目录");
            false
        }
        Err(_) => {
            warn!("D-Bus ShowItems 调用超时 (1500ms)，回退打开父目录");
            false
        }
    }
}

/// 构造 `pkexec` 参数列表：仅透传当前存在且非空的图形会话环境变量，并拼接目标可执行路径。
/// 参数：path - 待提权执行的目标路径；env_lookup - 环境变量查询函数。
/// 返回：存在需透传的环境变量时返回 `["env", "KEY=VAL", ..., path]`，否则返回 `[path]`。
fn build_pkexec_env_args(path: &str, env_lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut env_pairs = Vec::new();
    for key in PKEXEC_GUI_ENV_VARS {
        if let Some(val) = env_lookup(key).filter(|v| !v.is_empty()) {
            env_pairs.push(format!("{key}={val}"));
        }
    }
    let mut args = Vec::with_capacity(env_pairs.len() + 2);
    if !env_pairs.is_empty() {
        args.push("env".to_string());
        args.extend(env_pairs);
    }
    args.push(path.to_string());
    args
}

#[async_trait]
impl ShellExecutor for LinuxShellExecutor {
    async fn shell_open(&self, target: &OpenTarget) -> Result<(), HostApiError> {
        match target {
            OpenTarget::File(path) | OpenTarget::Folder(path) | OpenTarget::Url(path) => {
                open_path(path)
            }
        }
    }

    async fn shell_open_folder(&self, path: &str) -> Result<(), HostApiError> {
        let p = Path::new(path);
        let folder: PathBuf = if p.is_dir() {
            p.to_path_buf()
        } else {
            p.parent()
                .filter(|x| !x.as_os_str().is_empty())
                .map(|x| x.to_path_buf())
                .unwrap_or_else(|| {
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        PathBuf::from(".")
                    }
                })
        };
        let folder_str = folder.to_string_lossy().to_string();
        if p.is_file() && try_show_items_dbus(p).await {
            return Ok(());
        }
        open_path(&folder_str)
    }

    async fn shell_execute_elevation(&self, path: &str) -> Result<(), HostApiError> {
        if which_bin("pkexec") {
            let args = build_pkexec_env_args(path, |key| std::env::var(key).ok());
            return Command::new("pkexec")
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map(|_| ())
                .map_err(|e| HostApiError::ShellOperationFailed {
                    target: path.to_string(),
                    reason: format!("启动 pkexec 提权失败: {e}"),
                });
        }

        if std::env::var_os("SUDO_ASKPASS").is_some_and(|v| !v.is_empty()) && which_bin("sudo") {
            return Command::new("sudo")
                .arg("-A")
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map(|_| ())
                .map_err(|e| HostApiError::ShellOperationFailed {
                    target: path.to_string(),
                    reason: format!("启动 sudo -A 提权失败: {e}"),
                });
        }

        Err(HostApiError::ShellOperationFailed {
            target: path.to_string(),
            reason: "未找到图形提权程序（请安装 pkexec 或配置 SUDO_ASKPASS）".to_string(),
        })
    }

    async fn shell_execute_command(
        &self,
        command: &str,
        mode: CommandRunMode,
    ) -> Result<(), HostApiError> {
        match mode {
            CommandRunMode::Background => {
                debug!("后台执行: {command}");
                Command::new("sh")
                    .arg("-c")
                    .arg(command)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| HostApiError::ShellOperationFailed {
                        target: command.to_string(),
                        reason: e.to_string(),
                    })
            }
            CommandRunMode::Console { keep_open } => {
                let terminal = detect_terminal();
                let hold = if keep_open {
                    // 尽量在结束后保留；不同终端标志不同
                    match terminal.as_str() {
                        "gnome-terminal" => vec![
                            "--".to_string(),
                            "bash".into(),
                            "-lc".into(),
                            format!("{command}; exec bash"),
                        ],
                        "konsole" => vec![
                            "-e".into(),
                            "bash".into(),
                            "-lc".into(),
                            format!("{command}; exec bash"),
                        ],
                        "xfce4-terminal" => {
                            vec!["-e".into(), format!("bash -lc '{command}; exec bash'")]
                        }
                        "xterm" => vec![
                            "-hold".into(),
                            "-e".into(),
                            "sh".into(),
                            "-c".into(),
                            command.to_string(),
                        ],
                        other => vec![
                            "-e".into(),
                            "sh".into(),
                            "-c".into(),
                            format!("{command}; exec bash # via {other}"),
                        ],
                    }
                } else {
                    match terminal.as_str() {
                        "gnome-terminal" => vec![
                            "--".into(),
                            "bash".into(),
                            "-lc".into(),
                            command.to_string(),
                        ],
                        "konsole" => vec![
                            "-e".into(),
                            "bash".into(),
                            "-lc".into(),
                            command.to_string(),
                        ],
                        "xterm" => vec!["-e".into(), "sh".into(), "-c".into(), command.to_string()],
                        _ => vec!["-e".into(), "sh".into(), "-c".into(), command.to_string()],
                    }
                };
                Command::new(&terminal)
                    .args(&hold)
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| HostApiError::ShellOperationFailed {
                        target: command.to_string(),
                        reason: format!("启动终端 {terminal} 失败: {e}"),
                    })
            }
        }
    }

    /// Linux 端发行包为压缩归档，不支持安装器自动拉起安装。
    async fn launch_installer(
        &self,
        path: &str,
        _args: &[String],
        _ready_signal_path: &Path,
    ) -> Result<InstallerLaunchResult, HostApiError> {
        Err(HostApiError::ShellOperationFailed {
            target: path.to_string(),
            reason: "当前平台不支持安装包自动安装".to_string(),
        })
    }
}

fn which_bin(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {name} >/dev/null 2>&1"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn detect_terminal() -> String {
    for t in [
        "gnome-terminal",
        "konsole",
        "xfce4-terminal",
        "kgx",
        "xterm",
        "x-terminal-emulator",
    ] {
        if which_bin(t) {
            return t.to_string();
        }
    }
    "xterm".to_string()
}

#[cfg(test)]
mod tests {
    use super::{build_pkexec_env_args, build_show_items_uris_arg};
    use std::collections::HashMap;
    use std::path::Path;

    #[test]
    fn build_pkexec_env_args_forwards_only_present_gui_vars() {
        let vars = HashMap::from([
            ("DISPLAY", ":0"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("UNRELATED_SECRET", "ignore-me"),
            ("WAYLAND_DISPLAY", ""),
        ]);
        let args = build_pkexec_env_args("/usr/local/bin/hare", |k| {
            vars.get(k).map(|v| (*v).to_string())
        });
        assert_eq!(
            args,
            vec![
                "env",
                "DISPLAY=:0",
                "XDG_RUNTIME_DIR=/run/user/1000",
                "/usr/local/bin/hare",
            ]
        );

        let empty_args = build_pkexec_env_args("/usr/bin/app", |_| None);
        assert_eq!(empty_args, vec!["/usr/bin/app"]);
    }

    #[test]
    fn build_show_items_uris_arg_percent_encodes_spaces_and_unicode() {
        let arg = build_show_items_uris_arg(Path::new("/home/box/My Docs/测试's \"file\".txt"))
            .expect("absolute unix path must convert to file:// URI");
        assert_eq!(
            arg,
            "[\"file:///home/box/My%20Docs/%E6%B5%8B%E8%AF%95's%20%22file%22.txt\"]"
        );
    }
}
