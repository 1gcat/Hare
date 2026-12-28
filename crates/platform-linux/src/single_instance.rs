//! Linux 单实例：文件排他锁（`flock`）+ Unix 域套接字 JSON 通知。

use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions, Permissions, TryLockError};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::{info, warn};

/// 单实例套接字读写超时，避免慢速或挂起的本地客户端阻塞监听线程。
const INSTANCE_IO_TIMEOUT: Duration = Duration::from_secs(2);
/// 单实例消息体最大字节数（256 KiB），防止畸形大包耗尽内存。
const MAX_INSTANCE_MSG_BYTES: u64 = 256 * 1024;
/// 次要实例在检测到主实例锁后连接套接字的最大重试次数（覆盖主实例刚持锁尚未完成 `bind` 的瞬时窗口）。
const CONNECT_RETRY_ATTEMPTS: usize = 15;
/// 次要实例连接重试间隔。
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(20);

/// 进程级单实例锁文件句柄，在 `Primary` 生命周期内常驻以维持内核级排他锁。
static PRIMARY_LOCK: OnceLock<File> = OnceLock::new();

/// 第二实例通知回调。
pub type SecondaryInstanceCallback = Arc<dyn Fn(Vec<String>, String) + Send + Sync>;

/// 单实例获取结果。
///
/// 由 `acquire_single_instance` 返回给宿主入口，用于决定继续初始化或立即退出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleInstanceStatus {
    /// 当前进程成为主实例，已持有排他锁并启动套接字监听线程。
    Primary,
    /// 已有主实例运行，已尽力发送当前进程参数；调用方应退出。
    Secondary,
}

/// 单实例进程间传递的 JSON 载荷，携带次要实例的工作目录与命令行参数。
///
/// 仅限本文件 (`single_instance.rs`) 内使用，经由 Unix 域套接字跨进程传输，
/// 消除分隔符冲突并完整保留含 `|`、空格或非 ASCII 字符的参数。
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct SingleInstancePayload {
    /// 次要实例启动时的当前工作目录。
    #[serde(rename = "cwd", default)]
    cwd: String,
    /// 次要实例启动时的完整命令行参数列表。
    #[serde(rename = "args", default)]
    args: Vec<String>,
}

/// 解析单实例运行目录（优先 `XDG_RUNTIME_DIR`，回退缓存目录与临时目录）。
/// 参数：无。
/// 返回：用于存放单实例锁文件与套接字的目录路径。
fn runtime_base_dir() -> PathBuf {
    dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir)
}

/// 构造单实例 Unix 域套接字路径。
/// 参数：`app_id` - 应用唯一标识符。
/// 返回：`<runtime_dir>/<app_id>.sock` 路径。
fn socket_path(app_id: &str) -> PathBuf {
    runtime_base_dir().join(format!("{app_id}.sock"))
}

/// 构造与单实例套接字同目录的排他锁文件路径。
/// 参数：`app_id` - 应用唯一标识符。
/// 返回：`<runtime_dir>/<app_id>.lock` 路径。
fn lock_path(app_id: &str) -> PathBuf {
    runtime_base_dir().join(format!("{app_id}.lock"))
}

/// 将单实例载荷序列化为 JSON 字节。
/// 参数：`payload` - 待发送的次要实例载荷。
/// 返回：序列化后的 UTF-8 JSON 字节，失败时返回可读错误原因。
fn encode_payload(payload: &SingleInstancePayload) -> Result<Vec<u8>, String> {
    serde_json::to_vec(payload).map_err(|e| format!("序列化单实例 JSON 载荷失败: {e}"))
}

/// 从字节流按上限读取并反序列化单实例 JSON 载荷。
/// 参数：`reader` - 已配置读超时的连接或测试数据源。
/// 返回：解析成功返回 `Ok(SingleInstancePayload)`；读取超时、超长或 JSON 非法返回错误原因。
fn read_bounded_payload<R: Read>(reader: R) -> Result<SingleInstancePayload, String> {
    let mut buf = Vec::new();
    reader
        .take(MAX_INSTANCE_MSG_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取单实例消息失败: {e}"))?;
    if buf.len() as u64 > MAX_INSTANCE_MSG_BYTES {
        return Err(format!(
            "单实例消息超过上限（{} 字节）",
            MAX_INSTANCE_MSG_BYTES
        ));
    }
    serde_json::from_slice(&buf).map_err(|e| format!("解析单实例 JSON 载荷失败: {e}"))
}

/// 向已运行的主实例发送当前进程的工作目录与命令行参数（JSON 编码）。
/// 参数：`path` - 主实例监听的 Unix 域套接字路径；`max_attempts` - 连接重试次数上限。
/// 返回：成功连接并写入返回 `true`，重试耗尽仍失败返回 `false`。
fn notify_existing_primary(path: &Path, max_attempts: usize) -> bool {
    let payload = SingleInstancePayload {
        cwd: std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        args: std::env::args().collect(),
    };
    let bytes = match encode_payload(&payload) {
        Ok(b) => b,
        Err(err) => {
            warn!("{err}");
            return false;
        }
    };

    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        match UnixStream::connect(path) {
            Ok(mut stream) => {
                let _ = stream.set_write_timeout(Some(INSTANCE_IO_TIMEOUT));
                if let Err(err) = stream.write_all(&bytes) {
                    warn!("向已有 Hare 实例发送参数失败: {err}");
                    return false;
                }
                let _ = stream.shutdown(Shutdown::Write);
                info!("检测到已运行的 Hare 实例，已发送参数");
                return true;
            }
            Err(_) if attempt + 1 < attempts => {
                std::thread::sleep(CONNECT_RETRY_INTERVAL);
            }
            Err(err) => {
                warn!("连接已运行 Hare 实例套接字失败: {err}");
            }
        }
    }
    false
}

/// 清理陈旧套接字、绑定新监听器并启动后台接收线程。
/// 参数：`path` - 套接字路径；`callback` - 收到次要实例消息后的回调。
/// 返回：无；绑定失败时记录告警并允许调用方继续作为主实例运行。
fn bind_and_spawn_listener(path: &Path, callback: SecondaryInstanceCallback) {
    let _ = std::fs::remove_file(path);

    let listener = match UnixListener::bind(path) {
        Ok(l) => l,
        Err(e) => {
            warn!("绑定单实例套接字失败: {e}；继续以主实例运行");
            return;
        }
    };
    let _ = std::fs::set_permissions(path, Permissions::from_mode(0o600));

    if let Err(err) = std::thread::Builder::new()
        .name("hare-single-instance".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(INSTANCE_IO_TIMEOUT));
                match read_bounded_payload(stream) {
                    Ok(payload) => callback(payload.args, payload.cwd),
                    Err(err) => warn!("忽略无效单实例消息: {err}"),
                }
            }
        })
    {
        warn!("启动单实例监听线程失败: {err}");
    }
}

/// 尝试成为唯一实例；先对同目录 `.lock` 文件加非阻塞排他锁消除 unlink/bind TOCTOU 竞态，
/// 次要实例通过 Unix 域套接字以 JSON 发送参数后返回 `Secondary`。
/// 参数：`app_id` - 应用唯一标识符；`callback` - 主实例收到次要实例通知时的回调。
/// 返回：`Primary` 表示获得唯一实例权，`Secondary` 表示已有主实例在运行。
pub fn acquire_single_instance(
    app_id: &str,
    callback: SecondaryInstanceCallback,
) -> SingleInstanceStatus {
    let sock_path = socket_path(app_id);
    let lk_path = lock_path(app_id);
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    match OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lk_path)
    {
        Ok(lock_file) => match lock_file.try_lock() {
            Ok(()) => {
                // 保持排他锁文件句柄在进程整个生命周期内打开，防止其他实例竞态删除套接字。
                let _ = PRIMARY_LOCK.set(lock_file);
                bind_and_spawn_listener(&sock_path, callback);
                info!("单实例校验通过（排他文件锁 + Unix 套接字）");
                SingleInstanceStatus::Primary
            }
            Err(TryLockError::WouldBlock) => {
                notify_existing_primary(&sock_path, CONNECT_RETRY_ATTEMPTS);
                SingleInstanceStatus::Secondary
            }
            Err(TryLockError::Error(err)) => {
                warn!("获取单实例文件锁失败（{err}），回退套接字直连检测");
                if notify_existing_primary(&sock_path, 1) {
                    return SingleInstanceStatus::Secondary;
                }
                bind_and_spawn_listener(&sock_path, callback);
                SingleInstanceStatus::Primary
            }
        },
        Err(err) => {
            warn!("打开单实例锁文件失败（{err}），回退套接字直连检测");
            if notify_existing_primary(&sock_path, 1) {
                return SingleInstanceStatus::Secondary;
            }
            bind_and_spawn_listener(&sock_path, callback);
            SingleInstanceStatus::Primary
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn single_instance_payload_roundtrip_preserves_pipe_and_unicode() {
        let original = SingleInstancePayload {
            cwd: "/home/user/dir|with|pipes/中文".to_string(),
            args: vec![
                "hare".to_string(),
                "hare://open?q=a|b&x=1".to_string(),
                "line1\nline2".to_string(),
            ],
        };
        let encoded = encode_payload(&original).expect("encode json payload");
        let decoded = read_bounded_payload(Cursor::new(encoded)).expect("decode json payload");
        assert_eq!(decoded, original);
    }

    #[test]
    fn read_bounded_payload_rejects_oversized_messages() {
        let oversized = vec![b'a'; (MAX_INSTANCE_MSG_BYTES as usize) + 16];
        let err = read_bounded_payload(Cursor::new(oversized))
            .expect_err("oversized payload must be rejected");
        assert!(err.contains("超过上限"));
    }

    #[test]
    fn read_bounded_payload_rejects_malformed_json() {
        assert!(read_bounded_payload(Cursor::new(b"/tmp|arg1|arg2")).is_err());
        assert!(read_bounded_payload(Cursor::new(b"")).is_err());
    }
}
