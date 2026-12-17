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
pub fn register_protocol(exe: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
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
        // 写入 ~/.local/share/applications/hare-url.desktop 并 update-desktop-database（尽力）
        let apps = dirs::data_local_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "无 XDG data dir"))?
            .join("applications");
        std::fs::create_dir_all(&apps)?;
        let desktop = apps.join("hare-url.desktop");
        let content = format!(
            "[Desktop Entry]\nType=Application\nName=Hare URL Handler\nExec=\"{}\" %u\nMimeType=x-scheme-handler/hare;\nNoDisplay=true\n",
            exe.display()
        );
        std::fs::write(&desktop, content)?;
        let _ = std::process::Command::new("xdg-mime")
            .args(["default", "hare-url.desktop", "x-scheme-handler/hare"])
            .status();
        let _ = std::process::Command::new("update-desktop-database")
            .arg(&apps)
            .status();
        return Ok(());
    }
    #[allow(unreachable_code)]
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
