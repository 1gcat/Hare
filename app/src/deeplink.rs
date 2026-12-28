//! 深链接注册与分发。

use std::path::Path;
use std::sync::Arc;

use hare_core::runtime;
use hare_core::state::app_state::AppState;
use tracing::warn;
use url::Url;

/// 深链接 scheme。
const SCHEME: &str = "hare";

/// 把当前 exe 注册为 `hare://` 的处理程序。
/// 参数：exe - 当前应用可执行文件路径。
/// 返回：Windows 同步写入注册表的结果；Linux 投递到后台阻塞线程异步同步 `.desktop` 入口后立即返回 `Ok(())`。
pub fn register_protocol(exe: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let classes = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(format!("Software\\Classes\\{SCHEME}"))?;
        let (key, _) = classes;
        key.set_value("", &"URL:Hare Protocol")?;
        key.set_value("URL Protocol", &"")?;
        let (command, _) = key.create_subkey("shell\\open\\command")?;
        command.set_value("", &format!("\"{}\" \"%1\"", exe.display()))?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        let exe = exe.to_path_buf();
        runtime::spawn_blocking(move || {
            if let Err(error) = register_linux_protocol_blocking(&exe) {
                warn!("注册深链接协议失败: {error}");
            }
        });
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

/// 生成 Linux `hare-url.desktop` 文件的完整内容。
/// 参数：exe - 当前应用可执行文件路径。
/// 返回：符合 XDG Desktop Entry 规范的文本内容。
#[cfg(any(target_os = "linux", test))]
fn build_linux_desktop_content(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Hare URL Handler\nExec=\"{}\" %u\nMimeType=x-scheme-handler/hare;\nNoDisplay=true\n",
        exe.display()
    )
}

/// 仅当目标 `.desktop` 文件缺失或内容发生变化时写入磁盘。
/// 参数：desktop - 目标 `.desktop` 文件路径；content - 期望写入的完整内容。
/// 返回：实际写入磁盘返回 `Ok(true)`；已有完全一致内容时跳过写盘并返回 `Ok(false)`。
#[cfg(any(target_os = "linux", test))]
fn write_desktop_entry_if_changed(desktop: &Path, content: &str) -> std::io::Result<bool> {
    if let Ok(existing) = std::fs::read_to_string(desktop)
        && existing == content
    {
        return Ok(false);
    }
    std::fs::write(desktop, content)?;
    Ok(true)
}

/// 在后台阻塞线程中同步 Linux `hare://` 协议注册（内容未变更时跳过写盘与外部命令调用）。
/// 参数：exe - 当前应用可执行文件路径。
/// 返回：文件目录解析或写盘失败时返回 `Err`。
#[cfg(target_os = "linux")]
fn register_linux_protocol_blocking(exe: &Path) -> std::io::Result<()> {
    let apps = dirs::data_local_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "无 XDG data dir"))?
        .join("applications");
    std::fs::create_dir_all(&apps)?;
    let desktop = apps.join("hare-url.desktop");
    let content = build_linux_desktop_content(exe);
    if !write_desktop_entry_if_changed(&desktop, &content)? {
        return Ok(());
    }
    let _ = std::process::Command::new("xdg-mime")
        .args(["default", "hare-url.desktop", "x-scheme-handler/hare"])
        .status();
    let _ = std::process::Command::new("update-desktop-database")
        .arg(&apps)
        .status();
    Ok(())
}

/// 把命令行里的深链接写入等待表。
pub fn dispatch(state: &Arc<AppState>, args: &[String]) -> bool {
    let mut found = false;
    for arg in args {
        let Ok(url) = Url::parse(arg) else {
            continue;
        };
        if url.scheme() != SCHEME {
            continue;
        }
        let Some(domain) = url.domain().map(str::to_string) else {
            warn!(scheme = url.scheme(), "深链接缺少域名，已忽略");
            continue;
        };
        let pairs = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        tracing::info!("收到深链接: {domain}, {} 个参数", pairs.len());
        let state = state.clone();
        runtime::spawn(async move {
            state.get_waiting_hashmap().insert(domain, pairs).await;
        });
        found = true;
    }
    found
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{build_linux_desktop_content, write_desktop_entry_if_changed};

    #[test]
    fn desktop_entry_skips_rewrite_when_content_is_identical() {
        let dir = std::env::temp_dir().join(format!("hare-deeplink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let desktop = dir.join("hare-url.desktop");

        let v1 = build_linux_desktop_content(Path::new("/usr/bin/hare"));
        assert!(
            write_desktop_entry_if_changed(&desktop, &v1).expect("first write"),
            "首次写入必须返回 true"
        );
        assert!(
            !write_desktop_entry_if_changed(&desktop, &v1).expect("unchanged write"),
            "内容完全相同时必须跳过重写并返回 false"
        );

        let v2 = build_linux_desktop_content(Path::new("/opt/hare/hare"));
        assert!(
            write_desktop_entry_if_changed(&desktop, &v2).expect("updated write"),
            "可执行文件路径变更时必须重新写入并返回 true"
        );
        assert_eq!(std::fs::read_to_string(&desktop).expect("read back"), v2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
