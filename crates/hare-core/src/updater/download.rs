//! 安装包流式下载、多源自动故障转移、完整性校验（字节数 + SHA-256）、缓存复用与取消清理。

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::manifest::{
    UpdateHttpClients, UpdateSource, format_reqwest_error, should_retry_direct_without_proxy,
};
use super::{DownloadMirror, InstallerAsset};

/// 建立连接与接收响应头的超时时间。
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 流式下载期间单个数据块的空闲读超时时间。
const DOWNLOAD_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 进度回调最小时间节流间隔，避免高频推送导致界面过度重绘。
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(150);

/// 下载进度快照。
///
/// 由 `download_verified_installer` 节流推送给 `UpdateManager`，驱动设置「关于」页进度条与来源标识更新。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    /// 当前正在传输或命中的分发源。
    pub active_source: UpdateSource,
    /// 已下载字节数。
    pub downloaded_bytes: u64,
    /// 预期总字节数（可选）。
    pub total_bytes: Option<u64>,
}

/// 安装包下载与校验错误。
///
/// 仅在 `updater` 模块内流转，用于区分可故障转移的远端错误与应立即终止的取消/本地 I/O 错误。
#[derive(Debug, Error)]
pub enum DownloadError {
    /// 用户主动取消下载。
    #[error("下载已取消")]
    Cancelled,
    /// 网络传输失败或超时。
    #[error("网络下载失败: {0}")]
    Network(String),
    /// 远端返回非成功 HTTP 状态码。
    #[error("下载服务器返回异常状态: HTTP {0}")]
    HttpStatus(u16),
    /// 本地文件系统读写或重命名失败。
    #[error("写入临时文件失败: {0}")]
    Io(String),
    /// 实际下载字节数与清单声明不符。
    #[error("安装包大小校验失败（期望 {expected} 字节，实际 {actual} 字节）")]
    SizeMismatch {
        /// 清单声明的精确文件字节数。
        expected: u64,
        /// 实际接收的字节数。
        actual: u64,
    },
    /// 实际 SHA-256 摘要与清单声明不符。
    #[error("安装包完整性校验失败（SHA-256 不匹配，期望 {expected}，实际 {actual}）")]
    HashMismatch {
        /// 清单声明的预期小写 SHA-256 摘要。
        expected: String,
        /// 实际下载内容计算出的 SHA-256 摘要。
        actual: String,
    },
}

impl DownloadError {
    /// 判断错误是否源于远端镜像（连接、HTTP 状态或远端内容校验失败），允许切换到备用镜像重试。
    ///
    /// 返回：仅远端可恢复错误返回 `true`；用户取消与本地磁盘 I/O 错误返回 `false`。
    fn is_mirror_recoverable(&self) -> bool {
        matches!(
            self,
            Self::Network(_)
                | Self::HttpStatus(_)
                | Self::SizeMismatch { .. }
                | Self::HashMismatch { .. }
        )
    }
}

/// 返回默认的更新下载临时目录（`<temp_dir>/hare-updates`）。
pub fn default_update_dir() -> PathBuf {
    std::env::temp_dir().join("hare-updates")
}

/// 将字节切片编码为小写十六进制字符串。
///
/// 参数：`bytes` - 哈希摘要字节切片。
/// 返回：小写十六进制字符串。
fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 清理更新目录中不属于当前目标版本的残留 `.exe` / `.part` / `.sig` 文件，不触碰子目录。
///
/// 参数：`update_dir` - 更新临时目录；`keep_filename` - 需要保留用于校验复用的当前目标文件名（空字符串表示清理全部受管产物）。
/// 返回：无（单项删除失败仅记告警日志）。
pub(super) fn cleanup_stale_update_files(update_dir: &Path, keep_filename: &str) {
    let Ok(entries) = std::fs::read_dir(update_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == keep_filename {
            continue;
        }
        let is_managed_artifact =
            name_str.ends_with(".exe") || name_str.ends_with(".part") || name_str.ends_with(".sig");
        if is_managed_artifact
            && let Err(err) = std::fs::remove_file(entry.path())
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                path = %entry.path().display(),
                error = %err,
                "清理旧版更新临时文件失败"
            );
        }
    }
}

/// 校验磁盘已有文件是否与预期字节数及 SHA-256 完全吻合。
///
/// 参数：`path` - 本地文件路径；`expected_size` - 预期字节数；`expected_sha256` - 预期小写 64 位 SHA-256。
/// 返回：文件存在且大小与哈希均精确匹配时返回 `true`，否则返回 `false`。
fn verify_existing_file_sync(path: &Path, expected_size: u64, expected_sha256: &str) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() != expected_size {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let actual = encode_hex_lower(hasher.finalize().as_slice());
    actual.eq_ignore_ascii_case(expected_sha256)
}

/// 尽力删除临时 `.part` 文件。
async fn remove_part_best_effort(part_path: &Path) {
    if let Err(err) = tokio::fs::remove_file(part_path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            path = %part_path.display(),
            error = %err,
            "清理临时下载分片失败"
        );
    }
}

/// 向单个镜像地址发起流式下载并执行精确字节数与 SHA-256 校验，通过后原子重命名落盘。
///
/// 参数：`clients` - 当次下载构建的 HTTP 客户端对（主客户端跟随系统代理，建连失败时按需直连回退）；
///       `mirror` - 当前尝试的镜像地址；`asset` - 安装包元数据；
///       `final_path` - 目标最终路径；`part_path` - 临时分片路径；`cancel` - 取消令牌；`on_progress` - 进度回调。
/// 返回：成功返回 `final_path`；失败时保证清理 `.part` 后返回 `DownloadError`。
async fn download_from_single_mirror<F>(
    clients: &UpdateHttpClients,
    mirror: &DownloadMirror,
    asset: &InstallerAsset,
    final_path: &Path,
    part_path: &Path,
    cancel: &CancellationToken,
    on_progress: &mut F,
) -> Result<PathBuf, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    let user_agent = format!("Hare/{}", env!("CARGO_PKG_VERSION"));
    let started = Instant::now();
    let request_fut = clients
        .primary
        .get(&mirror.url)
        .header(reqwest::header::USER_AGENT, &user_agent)
        .send();

    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(DownloadError::Cancelled),
        result = tokio::time::timeout(DOWNLOAD_CONNECT_TIMEOUT, request_fut) => {
            match result {
                Ok(Ok(resp)) => resp,
                Ok(Err(err)) => {
                    if let Some(direct) = clients.direct_fallback.as_ref()
                        && should_retry_direct_without_proxy(&err)
                        && let Some(remaining) = DOWNLOAD_CONNECT_TIMEOUT.checked_sub(started.elapsed())
                        && !remaining.is_zero()
                    {
                        warn!(
                            source = mirror.source.display_name(),
                            url = %mirror.url,
                            error = %format_reqwest_error(&err),
                            "主客户端连接更新镜像失败，尝试绕过系统代理直连回退"
                        );
                        let direct_fut = direct
                            .get(&mirror.url)
                            .header(reqwest::header::USER_AGENT, &user_agent)
                            .send();
                        match tokio::select! {
                            _ = cancel.cancelled() => return Err(DownloadError::Cancelled),
                            direct_res = tokio::time::timeout(remaining, direct_fut) => direct_res,
                        } {
                            Ok(Ok(resp)) => resp,
                            Ok(Err(direct_err)) => {
                                return Err(DownloadError::Network(format_reqwest_error(&direct_err)));
                            }
                            Err(_) => return Err(DownloadError::Network("连接超时".to_string())),
                        }
                    } else {
                        return Err(DownloadError::Network(format_reqwest_error(&err)));
                    }
                }
                Err(_) => return Err(DownloadError::Network("连接超时".to_string())),
            }
        }
    };

    let status = response.status();
    if !status.is_success() {
        return Err(DownloadError::HttpStatus(status.as_u16()));
    }

    remove_part_best_effort(part_path).await;
    let mut part_file = tokio::fs::File::create(part_path)
        .await
        .map_err(|err| DownloadError::Io(err.to_string()))?;

    let total_bytes = Some(asset.size);
    let mut stream = response.bytes_stream();
    let mut hasher = Sha256::new();
    let mut downloaded_bytes: u64 = 0;
    let mut last_emit: Option<Instant> = None;
    let mut last_percent: u64 = 0;

    loop {
        let next_chunk = tokio::select! {
            _ = cancel.cancelled() => {
                drop(part_file);
                remove_part_best_effort(part_path).await;
                return Err(DownloadError::Cancelled);
            }
            chunk = tokio::time::timeout(DOWNLOAD_CHUNK_IDLE_TIMEOUT, stream.next()) => chunk,
        };

        let chunk_item = match next_chunk {
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(err))) => {
                drop(part_file);
                remove_part_best_effort(part_path).await;
                return Err(DownloadError::Network(err.to_string()));
            }
            Ok(None) => break,
            Err(_) => {
                drop(part_file);
                remove_part_best_effort(part_path).await;
                return Err(DownloadError::Network("下载响应读取超时".to_string()));
            }
        };

        downloaded_bytes = downloaded_bytes.saturating_add(chunk_item.len() as u64);
        if downloaded_bytes > asset.size {
            drop(part_file);
            remove_part_best_effort(part_path).await;
            return Err(DownloadError::SizeMismatch {
                expected: asset.size,
                actual: downloaded_bytes,
            });
        }

        if let Err(err) = part_file.write_all(&chunk_item).await {
            drop(part_file);
            remove_part_best_effort(part_path).await;
            return Err(DownloadError::Io(err.to_string()));
        }
        hasher.update(&chunk_item);

        let percent = downloaded_bytes.saturating_mul(100) / asset.size.max(1);
        let should_emit = last_emit.is_none_or(|prev| prev.elapsed() >= PROGRESS_EMIT_INTERVAL)
            || percent > last_percent;
        if should_emit {
            last_emit = Some(Instant::now());
            last_percent = percent;
            on_progress(DownloadProgress {
                active_source: mirror.source,
                downloaded_bytes,
                total_bytes,
            });
        }
    }

    if let Err(err) = part_file.flush().await {
        drop(part_file);
        remove_part_best_effort(part_path).await;
        return Err(DownloadError::Io(err.to_string()));
    }
    drop(part_file);

    if downloaded_bytes != asset.size {
        remove_part_best_effort(part_path).await;
        return Err(DownloadError::SizeMismatch {
            expected: asset.size,
            actual: downloaded_bytes,
        });
    }

    let actual_sha256 = encode_hex_lower(hasher.finalize().as_slice());
    if !actual_sha256.eq_ignore_ascii_case(&asset.sha256) {
        remove_part_best_effort(part_path).await;
        return Err(DownloadError::HashMismatch {
            expected: asset.sha256.clone(),
            actual: actual_sha256,
        });
    }

    on_progress(DownloadProgress {
        active_source: mirror.source,
        downloaded_bytes,
        total_bytes,
    });

    if let Err(err) = tokio::fs::remove_file(final_path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        remove_part_best_effort(part_path).await;
        return Err(DownloadError::Io(err.to_string()));
    }
    if let Err(err) = tokio::fs::rename(part_path, final_path).await {
        remove_part_best_effort(part_path).await;
        return Err(DownloadError::Io(err.to_string()));
    }

    Ok(final_path.to_path_buf())
}

/// 流式下载并强校验安装包（精确字节数 + SHA-256），支持安全缓存复用、多镜像自动故障转移、进度节流与取消清理。
///
/// 参数：`clients` - 当次下载构建的 HTTP 客户端对；`asset` - 经清单校验的安装包元数据（含按竞速排序的候选镜像列表）；
///       `update_dir` - 落盘目录；`cancel` - 取消令牌；`on_progress` - 节流后的进度回调。
/// 返回：校验通过后的最终安装包路径；取消、本地 I/O 失败或全部候选镜像均失败时返回 `DownloadError`。
pub(crate) async fn download_verified_installer<F>(
    clients: &UpdateHttpClients,
    asset: &InstallerAsset,
    update_dir: &Path,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<PathBuf, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }

    let Some(primary_mirror) = asset.download_urls.first() else {
        return Err(DownloadError::Network(
            "缺少可用的安装包下载地址".to_string(),
        ));
    };

    tokio::fs::create_dir_all(update_dir)
        .await
        .map_err(|err| DownloadError::Io(err.to_string()))?;

    let dir_for_cleanup = update_dir.to_path_buf();
    let keep_name = asset.name.clone();
    let _ = crate::runtime::spawn_blocking(move || {
        cleanup_stale_update_files(&dir_for_cleanup, &keep_name);
    })
    .await;

    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }

    let final_path = update_dir.join(&asset.name);
    let path_for_verify = final_path.clone();
    let expected_size = asset.size;
    let expected_sha256 = asset.sha256.clone();
    let cache_valid = crate::runtime::spawn_blocking(move || {
        verify_existing_file_sync(&path_for_verify, expected_size, &expected_sha256)
    })
    .await
    .unwrap_or(false);

    if cancel.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }

    if cache_valid {
        on_progress(DownloadProgress {
            active_source: primary_mirror.source,
            downloaded_bytes: asset.size,
            total_bytes: Some(asset.size),
        });
        return Ok(final_path);
    }

    let part_path = update_dir.join(format!("{}.part", asset.name));
    let mut last_error = None;

    for (idx, mirror) in asset.download_urls.iter().enumerate() {
        if idx > 0 {
            on_progress(DownloadProgress {
                active_source: mirror.source,
                downloaded_bytes: 0,
                total_bytes: Some(asset.size),
            });
        }
        match download_from_single_mirror(
            clients,
            mirror,
            asset,
            &final_path,
            &part_path,
            &cancel,
            &mut on_progress,
        )
        .await
        {
            Ok(path) => return Ok(path),
            Err(err) if err.is_mirror_recoverable() && idx + 1 < asset.download_urls.len() => {
                let next_source = asset.download_urls[idx + 1].source;
                warn!(
                    failed_source = mirror.source.display_name(),
                    next_source = next_source.display_name(),
                    error = %err,
                    "当前更新镜像下载失败，自动切换备用镜像重试"
                );
                last_error = Some(err);
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_error.unwrap_or_else(|| DownloadError::Network("所有候选镜像均下载失败".to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updater::{DownloadMirror, InstallerAsset};
    use axum::{Router, body::Body, http::StatusCode, routing::get};
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        encode_hex_lower(hasher.finalize().as_slice())
    }

    fn single_mirror_asset(name: &str, url: String, size: u64, sha256: String) -> InstallerAsset {
        InstallerAsset {
            name: name.to_string(),
            download_urls: vec![DownloadMirror {
                source: UpdateSource::Github,
                url,
            }],
            size,
            sha256,
        }
    }

    /// 构造已安装 `ring` 后端的测试用 HTTP 客户端对（禁用系统代理）。
    fn test_http_client() -> UpdateHttpClients {
        UpdateHttpClients::build(true)
    }

    #[tokio::test]
    async fn download_verified_installer_streams_verifies_sha256_and_renames() {
        let payload = vec![0x5A_u8; 64 * 1024];
        let payload_clone = payload.clone();
        let app = Router::new().route(
            "/setup.exe",
            get(move || {
                let data = payload_clone.clone();
                async move { data }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let asset = single_mirror_asset(
            "Hare-0.2.0-windows-x64-setup.exe",
            format!("http://{addr}/setup.exe"),
            payload.len() as u64,
            sha256_hex(&payload),
        );
        let mut progress_events = Vec::new();
        let path = download_verified_installer(
            &test_http_client(),
            &asset,
            dir.path(),
            CancellationToken::new(),
            |p| progress_events.push(p),
        )
        .await
        .expect("下载与校验应成功");

        assert_eq!(path, dir.path().join(&asset.name));
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert!(!dir.path().join(format!("{}.part", asset.name)).exists());
        assert!(!progress_events.is_empty());
        assert_eq!(
            progress_events.last().unwrap().downloaded_bytes,
            payload.len() as u64
        );
        server.abort();
    }

    #[tokio::test]
    async fn download_verified_installer_fails_over_to_fallback_mirror_on_error_or_corrupt_primary()
    {
        let payload = vec![0x3C_u8; 32 * 1024];
        let payload_clone = payload.clone();
        let corrupt_payload = vec![0xEE_u8; 32 * 1024];
        let app = Router::new()
            .route("/502.exe", get(|| async { StatusCode::BAD_GATEWAY }))
            .route(
                "/corrupt.exe",
                get(move || {
                    let bad = corrupt_payload.clone();
                    async move { bad }
                }),
            )
            .route(
                "/good.exe",
                get(move || {
                    let ok = payload_clone.clone();
                    async move { ok }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // 1. 主源 502 → 自动切换备用源成功
        let dir = tempfile::tempdir().unwrap();
        let asset = InstallerAsset {
            name: "Hare-0.2.0-windows-x64-setup.exe".to_string(),
            download_urls: vec![
                DownloadMirror {
                    source: UpdateSource::Cnb,
                    url: format!("http://{addr}/502.exe"),
                },
                DownloadMirror {
                    source: UpdateSource::Github,
                    url: format!("http://{addr}/good.exe"),
                },
            ],
            size: payload.len() as u64,
            sha256: sha256_hex(&payload),
        };
        let mut progress_sources = Vec::new();
        let path = download_verified_installer(
            &test_http_client(),
            &asset,
            dir.path(),
            CancellationToken::new(),
            |p| progress_sources.push(p.active_source),
        )
        .await
        .expect("主源 502 时应自动切换备用源成功");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert_eq!(progress_sources.last(), Some(&UpdateSource::Github));

        // 2. 主源 SHA-256 不匹配 → 清理分片后自动切换备用源成功
        let dir2 = tempfile::tempdir().unwrap();
        let asset_corrupt = InstallerAsset {
            name: "Hare-0.2.0-windows-x64-setup.exe".to_string(),
            download_urls: vec![
                DownloadMirror {
                    source: UpdateSource::Cnb,
                    url: format!("http://{addr}/corrupt.exe"),
                },
                DownloadMirror {
                    source: UpdateSource::Github,
                    url: format!("http://{addr}/good.exe"),
                },
            ],
            size: payload.len() as u64,
            sha256: sha256_hex(&payload),
        };
        let path2 = download_verified_installer(
            &test_http_client(),
            &asset_corrupt,
            dir2.path(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect("主源内容损坏时应自动切换备用源成功");
        assert_eq!(std::fs::read(&path2).unwrap(), payload);
        server.abort();
    }

    #[tokio::test]
    async fn download_verified_installer_reuses_cached_file_only_when_hash_matches() {
        let payload = b"valid-installer-binary-content".to_vec();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let payload_clone = payload.clone();
        let app = Router::new().route(
            "/setup.exe",
            get(move || {
                let hits = hits_clone.clone();
                let data = payload_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    data
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let asset = single_mirror_asset(
            "Hare-0.2.0-windows-x64-setup.exe",
            format!("http://{addr}/setup.exe"),
            payload.len() as u64,
            sha256_hex(&payload),
        );

        // 1. 磁盘已有合法缓存：直接复用，不发网络请求。
        let target = dir.path().join(&asset.name);
        std::fs::write(&target, &payload).unwrap();
        let reused = download_verified_installer(
            &test_http_client(),
            &asset,
            dir.path(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect("合法缓存应直接复用");
        assert_eq!(reused, target);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. 磁盘同路径文件大小相同但内容被篡改：必须拒绝复用并重新下载覆盖。
        let tampered = vec![b'X'; payload.len()];
        std::fs::write(&target, &tampered).unwrap();
        let redownloaded = download_verified_installer(
            &test_http_client(),
            &asset,
            dir.path(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect("篡改缓存应触发重新下载并覆盖");
        assert_eq!(redownloaded, target);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&target).unwrap(), payload);

        server.abort();
    }

    #[tokio::test]
    async fn download_verified_installer_rejects_size_mismatch_and_deletes_part() {
        let app = Router::new().route("/setup.exe", get(|| async { b"short".to_vec() }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let asset = single_mirror_asset(
            "Hare-0.2.0-windows-x64-setup.exe",
            format!("http://{addr}/setup.exe"),
            100,
            sha256_hex(&[0_u8; 100]),
        );
        let err = download_verified_installer(
            &test_http_client(),
            &asset,
            dir.path(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("字节数不匹配应失败");
        assert!(matches!(err, DownloadError::SizeMismatch { .. }));
        assert!(!dir.path().join(format!("{}.part", asset.name)).exists());
        assert!(!dir.path().join(&asset.name).exists());
        server.abort();
    }

    #[tokio::test]
    async fn download_verified_installer_rejects_sha256_mismatch_and_deletes_part() {
        let body = b"0123456789abcdef".to_vec();
        let app = Router::new().route(
            "/setup.exe",
            get({
                let body = body.clone();
                move || async move { body }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let asset = single_mirror_asset(
            "Hare-0.2.0-windows-x64-setup.exe",
            format!("http://{addr}/setup.exe"),
            body.len() as u64,
            "f".repeat(64),
        );
        let err = download_verified_installer(
            &test_http_client(),
            &asset,
            dir.path(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect_err("SHA-256 不匹配应失败");
        assert!(matches!(err, DownloadError::HashMismatch { .. }));
        assert!(!dir.path().join(format!("{}.part", asset.name)).exists());
        assert!(!dir.path().join(&asset.name).exists());
        server.abort();
    }

    #[tokio::test]
    async fn download_verified_installer_cleans_stale_files_in_update_dir() {
        let payload = b"fresh-installer".to_vec();
        let app = Router::new().route(
            "/setup.exe",
            get({
                let payload = payload.clone();
                move || async move { payload }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let old_exe = dir.path().join("Hare-0.1.0-windows-x64-setup.exe");
        let old_part = dir.path().join("Hare-0.1.0-windows-x64-setup.exe.part");
        let old_sig = dir.path().join("ready-123-abc.sig");
        let unrelated_dir = dir.path().join("keep-subdir");
        std::fs::write(&old_exe, b"old").unwrap();
        std::fs::write(&old_part, b"part").unwrap();
        std::fs::write(&old_sig, b"sig").unwrap();
        std::fs::create_dir(&unrelated_dir).unwrap();

        let asset = single_mirror_asset(
            "Hare-0.2.0-windows-x64-setup.exe",
            format!("http://{addr}/setup.exe"),
            payload.len() as u64,
            sha256_hex(&payload),
        );
        download_verified_installer(
            &test_http_client(),
            &asset,
            dir.path(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect("下载应成功");

        assert!(!old_exe.exists());
        assert!(!old_part.exists());
        assert!(!old_sig.exists());
        assert!(unrelated_dir.is_dir(), "不应误删无关子目录");
        server.abort();
    }

    #[tokio::test]
    async fn download_verified_installer_supports_cancellation_and_deletes_part() {
        let app = Router::new().route(
            "/slow.exe",
            get(|| async {
                let stream = futures_util::stream::unfold(0_usize, |step| async move {
                    if step >= 20 {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Some((Ok::<_, std::io::Error>(vec![b'a'; 1024]), step + 1))
                });
                Body::from_stream(stream)
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let asset = InstallerAsset {
            name: "Hare-0.2.0-windows-x64-setup.exe".to_string(),
            download_urls: vec![
                DownloadMirror {
                    source: UpdateSource::Cnb,
                    url: format!("http://{addr}/slow.exe"),
                },
                DownloadMirror {
                    source: UpdateSource::Github,
                    url: format!("http://{addr}/slow.exe"),
                },
            ],
            size: 20 * 1024,
            sha256: "b".repeat(64),
        };
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        crate::runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            cancel_trigger.cancel();
        });

        let err =
            download_verified_installer(&test_http_client(), &asset, dir.path(), cancel, |_| {})
                .await
                .expect_err("取消下载应返回 Cancelled 且不切备用源重试");
        assert!(matches!(err, DownloadError::Cancelled));
        assert!(!dir.path().join(format!("{}.part", asset.name)).exists());
        server.abort();
    }

    /// 回归测试 [M-18]：即便命中有效本地缓存，若取消令牌已触发仍必须返回 `DownloadError::Cancelled`。
    #[tokio::test]
    async fn download_verified_installer_honors_cancel_even_on_valid_cache_hit() {
        let payload = b"cached-installer-bytes".to_vec();
        let dir = tempfile::tempdir().unwrap();
        let asset = single_mirror_asset(
            "Hare-0.2.0-windows-x64-setup.exe",
            "http://127.0.0.1:1/unused.exe".to_string(),
            payload.len() as u64,
            sha256_hex(&payload),
        );
        std::fs::write(dir.path().join(&asset.name), &payload).unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel();

        let err =
            download_verified_installer(&test_http_client(), &asset, dir.path(), cancel, |_| {})
                .await
                .expect_err("取消令牌已触发时命中缓存也必须返回 Cancelled");
        assert!(matches!(err, DownloadError::Cancelled));
    }

    #[tokio::test]
    async fn download_verified_installer_falls_back_to_direct_client_when_proxy_is_dead() {
        let dead_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_proxy_addr = dead_proxy.local_addr().unwrap();
        drop(dead_proxy);

        let payload = vec![0x7B_u8; 16 * 1024];
        let payload_clone = payload.clone();
        let app = Router::new().route(
            "/setup.exe",
            get(move || {
                let data = payload_clone.clone();
                async move { data }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        crate::ensure_rustls_ring_provider();
        let dead_proxy_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{dead_proxy_addr}")).unwrap())
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let direct_client = reqwest::Client::builder().no_proxy().build().unwrap();
        let clients = UpdateHttpClients {
            primary: dead_proxy_client,
            direct_fallback: Some(direct_client),
        };

        let dir = tempfile::tempdir().unwrap();
        let asset = single_mirror_asset(
            "Hare-0.2.0-windows-x64-setup.exe",
            format!("http://{addr}/setup.exe"),
            payload.len() as u64,
            sha256_hex(&payload),
        );
        let path = download_verified_installer(
            &clients,
            &asset,
            dir.path(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .expect("死代理连接失败时应自动直连回退完成下载");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        server.abort();
    }
}
