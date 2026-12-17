//! Linux 单实例：抽象 Unix 域套接字锁文件。

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{info, warn};

/// 第二实例通知回调。
pub type SecondaryInstanceCallback = Arc<dyn Fn(Vec<String>, String) + Send + Sync>;

/// 单实例获取结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleInstanceStatus {
    Primary,
    Secondary,
}

fn socket_path(app_id: &str) -> PathBuf {
    let dir = dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir);
    dir.join(format!("{app_id}.sock"))
}

/// 尝试成为唯一实例；次要实例通过套接字通知主实例后返回 Secondary。
pub fn acquire_single_instance(
    app_id: &str,
    callback: SecondaryInstanceCallback,
) -> SingleInstanceStatus {
    let path = socket_path(app_id);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // 尝试连接已有实例
    if let Ok(mut stream) = UnixStream::connect(&path) {
        let cwd = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let args = std::env::args().collect::<Vec<_>>().join("|");
        let payload = format!("{cwd}|{args}");
        let _ = stream.write_all(payload.as_bytes());
        info!("检测到已运行的 Hare 实例，已发送参数");
        return SingleInstanceStatus::Secondary;
    }

    // 清理陈旧套接字
    let _ = std::fs::remove_file(&path);

    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            warn!("绑定单实例套接字失败: {e}；继续以主实例运行");
            return SingleInstanceStatus::Primary;
        }
    };

    std::thread::Builder::new()
        .name("hare-single-instance".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = String::new();
                let _ = stream.read_to_string(&mut buf);
                let mut parts = buf.splitn(2, '|');
                let cwd = parts.next().unwrap_or("").to_string();
                let args_joined = parts.next().unwrap_or("");
                let args: Vec<String> = if args_joined.is_empty() {
                    Vec::new()
                } else {
                    args_joined.split('|').map(|s| s.to_string()).collect()
                };
                callback(args, cwd);
            }
        })
        .ok();

    info!("单实例校验通过（Unix 套接字）");
    SingleInstanceStatus::Primary
}
