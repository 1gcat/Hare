use async_trait::async_trait;
use hare_plugin_api::host::{HostApiError, OpenTarget};
use hare_plugin_api::services::shell::{CommandRunMode, InstallerLaunchResult, ShellExecutor};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command as TokioCommand;
use tokio::time::timeout;
use tracing::{debug, warn};
use url::Url;

use crate::utils::{has_executable_in_path, reap_tokio_child};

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

/// 在阻塞线程池中调用 `open::that` 打开文件、目录或 URL，避免同步拉起 `xdg-open` 阻塞 Tokio 工作线程。
/// 参数：`path` - 待打开的目标路径或 URL。
/// 返回：打开成功返回 `Ok(())`，失败返回 `HostApiError::ShellOperationFailed`。
async fn open_path_async(path: String) -> Result<(), HostApiError> {
    let target = path.clone();
    tokio::task::spawn_blocking(move || {
        open::that(&path).map_err(|e| HostApiError::ShellOperationFailed {
            target: path,
            reason: e.to_string(),
        })
    })
    .await
    .map_err(|e| HostApiError::ShellOperationFailed {
        target,
        reason: format!("打开目标后台任务异常退出: {e}"),
    })?
}

/// 将命令字符串转义为可安全嵌入 POSIX/GLib 单引号字面量的内容。
/// 参数：`raw` - 原始命令文本。
/// 返回：将单引号 `'` 替换为 `'\''` 后的安全文本。
fn escape_single_quotes(raw: &str) -> String {
    raw.replace('\'', "'\\''")
}

/// 构造不同 Linux 终端模拟器执行命令的参数列表。
/// 参数：`terminal` - 检测到的终端可执行文件名；`command` - 待执行命令；`keep_open` - 执行结束后是否保留终端窗口。
/// 返回：传给终端进程的 argv 列表。
fn build_terminal_args(terminal: &str, command: &str, keep_open: bool) -> Vec<String> {
    if keep_open {
        match terminal {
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
                let escaped = escape_single_quotes(command);
                vec!["-e".into(), format!("bash -lc '{escaped}; exec bash'")]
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
        match terminal {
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
            "xfce4-terminal" => {
                let escaped = escape_single_quotes(command);
                vec!["-e".into(), format!("bash -lc '{escaped}'")]
            }
            _ => vec!["-e".into(), "sh".into(), "-c".into(), command.to_string()],
        }
    }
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

/// 提权命令解析结果 —— 表示在阻塞线程中完成 `$PATH` 探测后的待执行程序与参数。
///
/// 仅限本文件 (`shell.rs`) 内使用，供 `shell_execute_elevation` 卸载阻塞探测后异步拉起。
enum ElevationPlan {
    /// 通过 `pkexec` 提权执行。
    Pkexec {
        /// 传递给 `pkexec` 的完整参数列表（含透传环境变量与目标路径）。
        args: Vec<String>,
    },
    /// 通过配置了 `SUDO_ASKPASS` 的 `sudo -A` 提权执行。
    SudoAskpass,
    /// 当前环境缺少可用图形提权程序。
    Unavailable,
}

#[async_trait]
impl ShellExecutor for LinuxShellExecutor {
    async fn shell_open(&self, target: &OpenTarget) -> Result<(), HostApiError> {
        let path = match target {
            OpenTarget::File(path) | OpenTarget::Folder(path) | OpenTarget::Url(path) => {
                path.clone()
            }
        };
        open_path_async(path).await
    }

    async fn shell_open_folder(&self, path: &str) -> Result<(), HostApiError> {
        let path_owned = path.to_string();
        let (folder_str, is_file) = tokio::task::spawn_blocking(move || {
            let p = Path::new(&path_owned);
            let is_dir = p.is_dir();
            let is_file = !is_dir && p.is_file();
            let folder: PathBuf = if is_dir {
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
            (folder.to_string_lossy().into_owned(), is_file)
        })
        .await
        .map_err(|e| HostApiError::ShellOperationFailed {
            target: path.to_string(),
            reason: format!("检测路径类型后台任务异常退出: {e}"),
        })?;

        if is_file && try_show_items_dbus(Path::new(path)).await {
            return Ok(());
        }
        open_path_async(folder_str).await
    }

    async fn shell_execute_elevation(&self, path: &str) -> Result<(), HostApiError> {
        let path_owned = path.to_string();
        let plan = tokio::task::spawn_blocking(move || {
            if has_executable_in_path("pkexec") {
                let args = build_pkexec_env_args(&path_owned, |key| std::env::var(key).ok());
                ElevationPlan::Pkexec { args }
            } else if std::env::var_os("SUDO_ASKPASS").is_some_and(|v| !v.is_empty())
                && has_executable_in_path("sudo")
            {
                ElevationPlan::SudoAskpass
            } else {
                ElevationPlan::Unavailable
            }
        })
        .await
        .map_err(|e| HostApiError::ShellOperationFailed {
            target: path.to_string(),
            reason: format!("检测提权工具后台任务异常退出: {e}"),
        })?;

        match plan {
            ElevationPlan::Pkexec { args } => {
                let child = TokioCommand::new("pkexec")
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| HostApiError::ShellOperationFailed {
                        target: path.to_string(),
                        reason: format!("启动 pkexec 提权失败: {e}"),
                    })?;
                reap_tokio_child(child);
                Ok(())
            }
            ElevationPlan::SudoAskpass => {
                let child = TokioCommand::new("sudo")
                    .arg("-A")
                    .arg(path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| HostApiError::ShellOperationFailed {
                        target: path.to_string(),
                        reason: format!("启动 sudo -A 提权失败: {e}"),
                    })?;
                reap_tokio_child(child);
                Ok(())
            }
            ElevationPlan::Unavailable => Err(HostApiError::ShellOperationFailed {
                target: path.to_string(),
                reason: "未找到图形提权程序（请安装 pkexec 或配置 SUDO_ASKPASS）".to_string(),
            }),
        }
    }

    async fn shell_execute_command(
        &self,
        command: &str,
        mode: CommandRunMode,
    ) -> Result<(), HostApiError> {
        match mode {
            CommandRunMode::Background => {
                debug!("后台执行: {command}");
                let child = TokioCommand::new("sh")
                    .arg("-c")
                    .arg(command)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| HostApiError::ShellOperationFailed {
                        target: command.to_string(),
                        reason: e.to_string(),
                    })?;
                reap_tokio_child(child);
                Ok(())
            }
            CommandRunMode::Console { keep_open } => {
                let terminal = tokio::task::spawn_blocking(detect_terminal)
                    .await
                    .map_err(|e| HostApiError::ShellOperationFailed {
                        target: command.to_string(),
                        reason: format!("检测系统终端后台任务异常退出: {e}"),
                    })?;
                let args = build_terminal_args(&terminal, command, keep_open);
                let child = TokioCommand::new(&terminal)
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| HostApiError::ShellOperationFailed {
                        target: command.to_string(),
                        reason: format!("启动终端 {terminal} 失败: {e}"),
                    })?;
                reap_tokio_child(child);
                Ok(())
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

/// 按优先级在 `$PATH` 中查找可用的 Linux 终端模拟器（纯进程内查找，不拉起 shell）。
/// 参数：无。
/// 返回：命中的终端名称；均不存在时回退 `"xterm"`。
fn detect_terminal() -> String {
    for t in [
        "gnome-terminal",
        "konsole",
        "xfce4-terminal",
        "kgx",
        "xterm",
        "x-terminal-emulator",
    ] {
        if has_executable_in_path(t) {
            return t.to_string();
        }
    }
    "xterm".to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        build_pkexec_env_args, build_show_items_uris_arg, build_terminal_args, escape_single_quotes,
    };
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

    #[test]
    fn xfce4_terminal_args_escape_single_quotes() {
        assert_eq!(escape_single_quotes("echo 'hi'"), "echo '\\''hi'\\''");

        let keep_open_args = build_terminal_args("xfce4-terminal", "echo 'a'; id", true);
        assert_eq!(
            keep_open_args,
            vec!["-e", "bash -lc 'echo '\\''a'\\''; id; exec bash'"]
        );

        let close_args = build_terminal_args("xfce4-terminal", "echo 'a'", false);
        assert_eq!(close_args, vec!["-e", "bash -lc 'echo '\\''a'\\'''"]);
    }
}
