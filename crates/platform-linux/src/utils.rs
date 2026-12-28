//! Linux 平台工具函数。

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// 当前进程可执行文件所在目录。
/// 参数：无。
/// 返回：解析成功返回可执行文件所在目录，失败返回 `None`。
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// 在当前进程 `PATH` 环境变量中查找可执行文件路径（纯进程内查找，不拉起子 shell）。
/// 参数：`name` - 可执行文件名或包含 `/` 的显式路径。
/// 返回：找到满足普通文件且具可执行权限位的路径时返回 `Some(PathBuf)`，否则返回 `None`。
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    find_in_path_env(name, path_env.as_deref())
}

/// 判断当前进程 `PATH` 环境变量中是否存在指定可执行文件。
/// 参数：`name` - 可执行文件名或包含 `/` 的显式路径。
/// 返回：存在且可执行返回 `true`，否则返回 `false`。
pub(crate) fn has_executable_in_path(name: &str) -> bool {
    find_in_path(name).is_some()
}

/// 在给定 `PATH` 环境变量值中查找可执行文件路径。
/// 参数：`name` - 可执行文件名或显式路径；`path_env` - `PATH` 原始环境变量值。
/// 返回：命中可执行文件返回 `Some(PathBuf)`，否则返回 `None`。
fn find_in_path_env(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let direct = Path::new(name);
        return is_executable_file(direct).then(|| direct.to_path_buf());
    }
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// 判断目标路径是否为普通文件（跟随符号链接）且具备任意可执行权限位（`0o111`）。
/// 参数：`path` - 待校验文件路径。
/// 返回：是普通文件且可执行返回 `true`，否则返回 `false`。
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

/// 异步回收已拉起的子进程句柄，防止包装器进程（如 `gtk-launch`/`gio`/`pkexec`/`sh`）残留为僵尸进程。
/// 参数：`child` - 已由 `tokio::process::Command::spawn` 启动的子进程句柄。
/// 返回：无；在 Tokio 后台任务中等待子进程退出。
pub(crate) fn reap_tokio_child(mut child: tokio::process::Child) {
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs::{self, Permissions};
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
    fn find_in_path_env_checks_executable_bit_and_ignores_directories() {
        let root = make_temp_dir("hare-utils-path");
        let exec_file = root.join("my-tool");
        let non_exec_file = root.join("not-exec");
        let sub_dir = root.join("dir-entry");

        fs::write(&exec_file, "#!/bin/sh\n").expect("write exec");
        fs::set_permissions(&exec_file, Permissions::from_mode(0o755)).expect("chmod exec");
        fs::write(&non_exec_file, "plain").expect("write non-exec");
        fs::set_permissions(&non_exec_file, Permissions::from_mode(0o644)).expect("chmod non-exec");
        fs::create_dir_all(&sub_dir).expect("create subdir");

        let path_env = OsString::from(root.as_os_str());
        assert_eq!(
            find_in_path_env("my-tool", Some(&path_env)),
            Some(exec_file.clone())
        );
        assert_eq!(find_in_path_env("not-exec", Some(&path_env)), None);
        assert_eq!(find_in_path_env("dir-entry", Some(&path_env)), None);
        assert_eq!(find_in_path_env("", Some(&path_env)), None);
        assert_eq!(
            find_in_path_env(exec_file.to_str().expect("utf8"), None),
            Some(exec_file)
        );

        let _ = fs::remove_dir_all(&root);
    }
}
