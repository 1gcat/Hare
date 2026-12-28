use async_trait::async_trait;
use freedesktop_desktop_entry::{DesktopEntry, Iter as DesktopIter, default_paths};
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::app::AppLauncher;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio::process::Command as TokioCommand;
use tracing::{info, warn};

use crate::utils::{has_executable_in_path, reap_tokio_child};

/// 通过 gtk-launch / gio / 解析 `.desktop` 的 `Exec=` 启动应用。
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

/// 在阻塞线程中扫描 XDG `.desktop` 目录、查 `$PATH` 并构造待拉起的启动命令。
/// 参数：`app_id` - desktop id 或可执行路径；`args` - 可选命令行参数。
/// 返回：构造好的标准库 `Command`，无法解析对应应用时返回 `HostApiError::AppLaunchFailed`。
fn resolve_launch_command(app_id: &str, args: Option<&[String]>) -> Result<Command, HostApiError> {
    let desktop_path = find_desktop_file(app_id);
    let desktop_id = normalize_desktop_id(app_id, desktop_path.as_deref());

    if let Some(path) = desktop_path.as_deref() {
        if has_executable_in_path("gtk-launch") {
            let mut c = Command::new("gtk-launch");
            c.arg(&desktop_id);
            if let Some(args) = args {
                c.args(args);
            }
            Ok(c)
        } else if has_executable_in_path("gio") {
            // gio launch 要求传入 .desktop 文件的完整路径，传裸 desktop id 会直接退出失败。
            let mut c = Command::new("gio");
            c.arg("launch").arg(path);
            if let Some(args) = args {
                c.args(args);
            }
            Ok(c)
        } else {
            build_command_from_desktop_file(path, args).map_err(|reason| {
                HostApiError::AppLaunchFailed {
                    app_id: app_id.to_string(),
                    reason,
                }
            })
        }
    } else if Path::new(app_id).is_file() {
        let mut c = Command::new(app_id);
        if let Some(args) = args {
            c.args(args);
        }
        Ok(c)
    } else if has_executable_in_path("gtk-launch") {
        let mut c = Command::new("gtk-launch");
        c.arg(&desktop_id);
        if let Some(args) = args {
            c.args(args);
        }
        Ok(c)
    } else {
        Err(HostApiError::AppLaunchFailed {
            app_id: app_id.to_string(),
            reason: "未找到对应的 .desktop 文件或可执行路径，且系统缺少 gtk-launch".into(),
        })
    }
}

#[async_trait]
impl AppLauncher for LinuxAppLauncher {
    async fn launch_app(&self, app_id: &str, args: Option<&[String]>) -> Result<u32, HostApiError> {
        let app_id_owned = app_id.to_string();
        let args_owned = args.map(|a| a.to_vec());
        let std_cmd = tokio::task::spawn_blocking(move || {
            resolve_launch_command(&app_id_owned, args_owned.as_deref())
        })
        .await
        .map_err(|e| HostApiError::AppLaunchFailed {
            app_id: app_id.to_string(),
            reason: format!("解析应用启动命令后台任务异常退出: {e}"),
        })??;

        let mut cmd = TokioCommand::from(std_cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let child = cmd.spawn().map_err(|e| HostApiError::AppLaunchFailed {
            app_id: app_id.to_string(),
            reason: e.to_string(),
        })?;
        let pid = child.id().unwrap_or(0);
        reap_tokio_child(child);
        info!("已启动应用 {app_id} (pid={pid})");
        Ok(pid)
    }
}

/// 生成供 `gtk-launch` 使用的 `<desktop_id>.desktop` 名称。
///
/// 参数：`app_id` - 调用方传入的 desktop id 或 `.desktop` 文件路径；
///       `desktop_path` - 已解析的 `.desktop` 文件路径（可选）。
/// 返回：带 `.desktop` 后缀的 desktop id。
fn normalize_desktop_id(app_id: &str, desktop_path: Option<&Path>) -> String {
    if let Some(path) = desktop_path {
        if let Ok(entry) = DesktopEntry::from_path(path, None::<&[&str]>) {
            return format!("{}.desktop", entry.id());
        }
        if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
            return file_name.to_string();
        }
    }
    if app_id.ends_with(".desktop") {
        app_id.to_string()
    } else {
        format!("{app_id}.desktop")
    }
}

/// 在标准 XDG applications 目录中查找与 `app_id` 匹配的 `.desktop` 文件路径。
///
/// 参数：`app_id` - desktop id（可带或不带 `.desktop` 后缀）或 `.desktop` 文件路径。
/// 返回：匹配到的 `.desktop` 文件完整路径。
fn find_desktop_file(app_id: &str) -> Option<PathBuf> {
    find_desktop_file_in(app_id, default_paths())
}

/// 在指定搜索目录集合中查找与 `app_id` 匹配的 `.desktop` 文件路径。
///
/// 参数：`app_id` - desktop id 或 `.desktop` 文件路径；`search_dirs` - 按优先级排列的 XDG 目录迭代器。
/// 返回：命中时返回完整路径，未找到返回 `None`。
fn find_desktop_file_in<I>(app_id: &str, search_dirs: I) -> Option<PathBuf>
where
    I: Iterator<Item = PathBuf>,
{
    let as_path = Path::new(app_id);
    if as_path.is_file()
        && as_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"))
    {
        return Some(as_path.to_path_buf());
    }

    let expected_id = app_id.strip_suffix(".desktop").unwrap_or(app_id);
    for path in DesktopIter::new(search_dirs) {
        if let Ok(entry) = DesktopEntry::from_path(path.clone(), None::<&[&str]>)
            && entry.id() == expected_id
        {
            return Some(path);
        }
    }
    None
}

/// 直接解析 `.desktop` 文件的 `Exec=` 字段构造启动命令（无 `gtk-launch`/`gio` 时的回退路径）。
///
/// 参数：`desktop_path` - `.desktop` 文件路径；`args` - 可选传入的 URI/文件参数。
/// 返回：可直接 `spawn` 的 `Command`；解析失败或 `Exec=` 为空时返回可读错误原因。
fn build_command_from_desktop_file(
    desktop_path: &Path,
    args: Option<&[String]>,
) -> Result<Command, String> {
    let locales = freedesktop_desktop_entry::get_languages_from_env();
    let entry = DesktopEntry::from_path(desktop_path, Some(locales.as_slice()))
        .map_err(|e| format!("读取 .desktop 文件失败 ({}): {e}", desktop_path.display()))?;
    let uri_refs: Vec<&str> = args.unwrap_or(&[]).iter().map(String::as_str).collect();
    let argv = entry
        .parse_exec_with_uris(&uri_refs, &locales)
        .map_err(|e| format!("解析 .desktop Exec 失败 ({}): {e}", desktop_path.display()))?;
    let Some((program, rest)) = argv.split_first() else {
        return Err(format!(
            ".desktop 文件的 Exec 字段为空 ({})",
            desktop_path.display()
        ));
    };
    let mut cmd = Command::new(program);
    cmd.args(rest);
    if let Some(work_dir) = entry.path() {
        let dir = Path::new(work_dir);
        if !work_dir.is_empty() && dir.is_dir() {
            cmd.current_dir(dir);
        } else if !work_dir.is_empty() {
            warn!(
                desktop = %desktop_path.display(),
                work_dir,
                ".desktop 声明的工作目录不存在，忽略 Path 字段"
            );
        }
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn find_desktop_file_in_resolves_bare_id_and_direct_path() {
        let root = make_temp_dir("hare-launcher-find");
        let desktop_file = root.join("org.example.demo.desktop");
        fs::write(
            &desktop_file,
            "[Desktop Entry]\nType=Application\nName=Demo\nExec=/usr/bin/true %u\n",
        )
        .expect("write desktop file");

        assert_eq!(
            find_desktop_file_in("org.example.demo", std::iter::once(root.clone())),
            Some(desktop_file.clone())
        );
        assert_eq!(
            find_desktop_file_in("org.example.demo.desktop", std::iter::once(root.clone())),
            Some(desktop_file.clone())
        );
        assert_eq!(
            find_desktop_file_in(
                desktop_file.to_str().expect("utf8 path"),
                std::iter::empty()
            ),
            Some(desktop_file.clone())
        );
        assert_eq!(
            find_desktop_file_in("nonexistent.app", std::iter::once(root.clone())),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_command_from_desktop_file_parses_exec_and_uris() {
        let root = make_temp_dir("hare-launcher-exec");
        let desktop_file = root.join("demo.desktop");
        fs::write(
            &desktop_file,
            "[Desktop Entry]\nType=Application\nName=Demo\nExec=/bin/echo --hello %f\n",
        )
        .expect("write desktop file");

        let args = vec!["world.txt".to_string()];
        let cmd = build_command_from_desktop_file(&desktop_file, Some(&args)).expect("parse exec");
        assert_eq!(cmd.get_program(), "/bin/echo");
        let parsed_args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(parsed_args, vec!["--hello", "world.txt"]);

        let _ = fs::remove_dir_all(&root);
    }
}
