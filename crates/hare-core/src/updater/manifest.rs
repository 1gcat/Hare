//! 静态 `latest.json` 版本清单解析、校验与拉取。

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Url;

use super::{InstallKind, InstallerAsset, ReleaseInfo};

/// 默认静态更新清单地址（走 GitHub Releases 静态下载 CDN，不消耗 GitHub API 限额）。
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/1gcat/Hare/releases/latest/download/latest.json";

/// 支持的清单 schema 版本号。
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// 单个清单端点的 HTTP 请求超时时间。
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// 静态更新清单响应体的最大字节上限（1 MiB），防止异常或恶意响应耗尽内存。
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// 展示用更新说明的最大字符数上限。
const MAX_RELEASE_NOTES_CHARS: usize = 1600;

/// 静态 `latest.json` 中的单个产物条目。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestAsset {
    /// 产物文件名。
    pub name: String,
    /// 产物下载地址。
    pub url: String,
    /// 产物精确字节数。
    pub size: u64,
    /// 产物 SHA-256 十六进制摘要。
    pub sha256: String,
}

/// 静态 `latest.json` 版本清单结构（由 `.github/workflows/release.yml` 生成）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateManifest {
    /// 清单结构版本号，当前固定为 `1`。
    pub schema_version: u32,
    /// 语义版本号（如 `0.1.4`）。
    pub version: String,
    /// 发布标签名（如 `v0.1.4`）。
    pub tag_name: String,
    /// 是否为预发布版本。
    #[serde(default)]
    pub prerelease: bool,
    /// 发布时间（可选 ISO-8601 字符串）。
    #[serde(default)]
    pub published_at: Option<String>,
    /// GitHub Release 网页地址。
    pub release_url: String,
    /// 发布说明正文。
    #[serde(default)]
    pub notes: String,
    /// 各平台与形态产物索引（如 `windows-x64-installer`）。
    #[serde(default)]
    pub assets: HashMap<String, ManifestAsset>,
}

/// 对静态清单完成版本比较与资产解析后的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestCheckOutcome {
    /// 当前版本不低于最新稳定版（或远端为预发布版）。
    UpToDate,
    /// 检测到更高稳定版本。
    Available(ReleaseInfo),
}

/// 生成预期 Windows 安装包文件名。
/// 参数：`version` - 规范化语义版本号；`arch` - 架构标识（`x64` / `arm64`）。
/// 返回：形如 `Hare-0.1.4-windows-x64-setup.exe` 的精确文件名。
pub fn expected_windows_installer_name(version: &str, arch: &str) -> String {
    format!("Hare-{version}-windows-{arch}-setup.exe")
}

/// 校验 URL 是否合法且仅使用受信任协议。
/// 参数：`raw` - 待校验 URL；`allow_loopback_http` - 仅测试桩允许 `http://127.0.0.1` / `http://[::1]`。
/// 返回：合法返回 `true`，否则返回 `false`。
pub(crate) fn is_allowed_url(raw: &str, allow_loopback_http: bool) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    match parsed.scheme() {
        "https" => parsed.host_str().is_some_and(|host| !host.is_empty()),
        "http" if allow_loopback_http => {
            matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        }
        _ => false,
    }
}

/// 校验字符串是否为合法的 64 位十六进制 SHA-256 摘要。
/// 参数：`raw` - 待校验摘要字符串。
/// 返回：合法返回规范化小写 64 位字符串，否则返回 `None`。
pub fn normalize_sha256_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// 裁剪发布说明：去除末尾固定「产物说明」大段模板与多余空行，并限制展示字符上限。
/// 参数：`raw` - 清单原始 `notes` 文本。
/// 返回：适合在设置「关于」页展示的精简摘要。
pub fn trim_release_notes(raw: &str) -> String {
    let without_artifacts = match raw.find("## 产物说明") {
        Some(idx) => &raw[..idx],
        None => raw,
    };
    let mut cleaned_lines = Vec::new();
    let mut prev_blank = false;
    for line in without_artifacts.lines() {
        let trimmed = line.trim_end();
        let is_blank = trimmed.trim().is_empty();
        if is_blank {
            if !prev_blank && !cleaned_lines.is_empty() {
                cleaned_lines.push("");
            }
        } else {
            cleaned_lines.push(trimmed);
        }
        prev_blank = is_blank;
    }
    let joined = cleaned_lines.join("\n").trim().to_string();
    if joined.chars().count() <= MAX_RELEASE_NOTES_CHARS {
        return joined;
    }
    let truncated: String = joined.chars().take(MAX_RELEASE_NOTES_CHARS).collect();
    format!("{}…", truncated.trim_end())
}

/// 去除可选 `v` / `V` 前缀并解析语义版本号。
/// 参数：`raw` - 原始版本号或标签字符串。
/// 返回：解析成功返回 `semver::Version`，否则返回错误消息。
fn parse_semver(raw: &str) -> Result<semver::Version, String> {
    let stripped = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim());
    semver::Version::parse(stripped).map_err(|err| format!("无效版本号 `{raw}`: {err}"))
}

/// 评估静态更新清单：校验 schema、比较版本并按当前运行形态与架构解析安装包资产。
/// 参数：`manifest` - 已反序列化的清单；`current_version` - 当前运行版本；
///       `install_kind` - 当前发行形态；`arch_label` - 当前架构标识（`x64` / `arm64` / `None`）。
/// 返回：`UpToDate` 或 `Available(ReleaseInfo)`；清单 schema/版本/release_url 非法时返回 `Err`。
pub fn evaluate_manifest(
    manifest: &UpdateManifest,
    current_version: &str,
    install_kind: InstallKind,
    arch_label: Option<&str>,
) -> Result<ManifestCheckOutcome, String> {
    evaluate_manifest_with_url_policy(manifest, current_version, install_kind, arch_label, false)
}

/// 内部可配置 URL 策略的清单评估入口（生产路径固定 `allow_loopback_http = false`）。
pub(crate) fn evaluate_manifest_with_url_policy(
    manifest: &UpdateManifest,
    current_version: &str,
    install_kind: InstallKind,
    arch_label: Option<&str>,
    allow_loopback_http: bool,
) -> Result<ManifestCheckOutcome, String> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(format!(
            "不支持的更新清单版本: {}（期望 {}）",
            manifest.schema_version, MANIFEST_SCHEMA_VERSION
        ));
    }

    let current = parse_semver(current_version)?;
    let latest = parse_semver(&manifest.version)?;
    if manifest.prerelease || !latest.pre.is_empty() || latest <= current {
        return Ok(ManifestCheckOutcome::UpToDate);
    }

    if !is_allowed_url(&manifest.release_url, allow_loopback_http) {
        return Err(format!(
            "更新清单包含不安全的发布页链接: {}",
            manifest.release_url
        ));
    }

    let normalized_version = latest.to_string();
    let tag_name = if manifest.tag_name.trim().is_empty() {
        format!("v{normalized_version}")
    } else {
        manifest.tag_name.trim().to_string()
    };

    let installer_asset = if install_kind.supports_auto_install() {
        resolve_windows_installer_asset(
            manifest,
            &normalized_version,
            install_kind,
            arch_label,
            allow_loopback_http,
        )
    } else {
        None
    };

    Ok(ManifestCheckOutcome::Available(ReleaseInfo {
        version: normalized_version,
        tag_name,
        release_url: manifest.release_url.trim().to_string(),
        published_at: manifest
            .published_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        notes: trim_release_notes(&manifest.notes),
        installer_asset,
    }))
}

/// 从清单中严格校验并提取 Windows 安装包资产；任一安全或完整性字段不合规均降级返回 `None`。
fn resolve_windows_installer_asset(
    manifest: &UpdateManifest,
    normalized_version: &str,
    install_kind: InstallKind,
    arch_label: Option<&str>,
    allow_loopback_http: bool,
) -> Option<InstallerAsset> {
    let arch = arch_label?;
    let key = install_kind.asset_key(arch);
    let asset = manifest.assets.get(&key)?;
    let expected_name = expected_windows_installer_name(normalized_version, arch);
    if asset.name != expected_name {
        warn!(
            asset_key = %key,
            actual = %asset.name,
            expected = %expected_name,
            "安装包文件名与预期模板不符，已降级为手动下载"
        );
        return None;
    }
    if asset.size == 0 {
        warn!(asset_key = %key, "安装包大小字段为 0，已降级为手动下载");
        return None;
    }
    let Some(sha256) = normalize_sha256_hex(&asset.sha256) else {
        warn!(asset_key = %key, "安装包 SHA-256 摘要格式无效，已降级为手动下载");
        return None;
    };
    if !is_allowed_url(&asset.url, allow_loopback_http) {
        warn!(asset_key = %key, url = %asset.url, "安装包下载链接协议不安全，已降级为手动下载");
        return None;
    }
    Some(InstallerAsset {
        name: asset.name.clone(),
        download_url: asset.url.trim().to_string(),
        size: asset.size,
        sha256,
    })
}

/// 以分块方式有界读取更新清单 HTTP 响应字节，超过 `max_bytes` 时立即中止并返回错误。
///
/// 参数：`response` - HTTP 响应句柄；`max_bytes` - 允许的最大响应体字节数。
/// 返回：完整响应字节缓冲区；网络读取失败或超限时返回可读中文错误。
async fn read_bounded_manifest_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(content_len) = response.content_length()
        && content_len > max_bytes as u64
    {
        return Err(format!("更新清单响应体超过大小上限（{max_bytes} 字节）"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("读取更新清单响应失败: {err}"))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("更新清单响应体超过大小上限（{max_bytes} 字节）"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// 按顺序向清单端点列表发起 HTTP GET 拉取并解析 `UpdateManifest`。
/// 参数：`client` - 复用 HTTP 客户端；`endpoints` - 候选清单 URL 列表；`current_version` - 当前版本（写入 User-Agent）。
/// 返回：首个成功响应解析出的 `UpdateManifest`；全部端点失败时返回最后一次可读错误。
pub async fn fetch_latest_manifest(
    client: &reqwest::Client,
    endpoints: &[String],
    current_version: &str,
) -> Result<UpdateManifest, String> {
    if endpoints.is_empty() {
        return Err("未配置可用的更新清单地址".to_string());
    }
    let user_agent = format!("Hare/{current_version}");
    let mut last_error = String::new();

    for endpoint in endpoints {
        let response = match client
            .get(endpoint)
            .header(reqwest::header::USER_AGENT, &user_agent)
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(MANIFEST_REQUEST_TIMEOUT)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                warn!(endpoint = %endpoint, error = %err, "请求更新清单失败");
                last_error = format!("网络请求失败: {err}");
                continue;
            }
        };

        let status = response.status();
        if !status.is_success() {
            warn!(endpoint = %endpoint, status = %status, "更新清单返回非成功状态码");
            last_error = format!("服务器返回异常状态: HTTP {}", status.as_u16());
            continue;
        }

        let body = match tokio::time::timeout(
            MANIFEST_REQUEST_TIMEOUT,
            read_bounded_manifest_bytes(response, MAX_MANIFEST_BYTES),
        )
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) => {
                warn!(endpoint = %endpoint, error = %err, "读取更新清单响应失败");
                last_error = err;
                continue;
            }
            Err(_) => {
                warn!(endpoint = %endpoint, "读取更新清单响应超时");
                last_error = "读取更新清单响应超时".to_string();
                continue;
            }
        };

        match serde_json::from_slice::<UpdateManifest>(&body) {
            Ok(manifest) => return Ok(manifest),
            Err(err) => {
                warn!(endpoint = %endpoint, error = %err, "解析更新清单 JSON 失败");
                last_error = format!("解析更新清单失败: {err}");
            }
        }
    }

    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime;
    use crate::updater::InstallKind;
    use axum::{Router, http::StatusCode, routing::get};
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    fn sample_sha256() -> String {
        "a".repeat(64)
    }

    fn sample_manifest(version: &str, prerelease: bool) -> UpdateManifest {
        let mut assets = HashMap::new();
        assets.insert(
            "windows-x64-installer".to_string(),
            ManifestAsset {
                name: format!("Hare-{version}-windows-x64-setup.exe"),
                url: format!(
                    "https://github.com/1gcat/Hare/releases/download/v{version}/Hare-{version}-windows-x64-setup.exe"
                ),
                size: 1024 * 1024,
                sha256: sample_sha256(),
            },
        );
        assets.insert(
            "windows-arm64-installer".to_string(),
            ManifestAsset {
                name: format!("Hare-{version}-windows-arm64-setup.exe"),
                url: format!(
                    "https://github.com/1gcat/Hare/releases/download/v{version}/Hare-{version}-windows-arm64-setup.exe"
                ),
                size: 2048 * 1024,
                sha256: sample_sha256(),
            },
        );
        UpdateManifest {
            schema_version: 1,
            version: version.to_string(),
            tag_name: format!("v{version}"),
            prerelease,
            published_at: Some("2026-12-23T08:00:00Z".to_string()),
            release_url: format!("https://github.com/1gcat/Hare/releases/tag/v{version}"),
            notes: "## 更新记录\n- 新功能\n\n## 产物说明\n- 冗余说明".to_string(),
            assets,
        }
    }

    #[test]
    fn evaluate_manifest_detects_newer_windows_x64_and_arm64_installer() {
        let manifest = sample_manifest("0.2.0", false);
        for arch in ["x64", "arm64"] {
            let outcome = evaluate_manifest(
                &manifest,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some(arch),
            )
            .expect("合法新版清单应解析成功");
            match outcome {
                ManifestCheckOutcome::Available(info) => {
                    assert_eq!(info.version, "0.2.0");
                    assert_eq!(info.tag_name, "v0.2.0");
                    let asset = info
                        .installer_asset
                        .expect("Windows 安装版应命中对应架构安装包");
                    assert_eq!(asset.name, format!("Hare-0.2.0-windows-{arch}-setup.exe"));
                    assert_eq!(asset.sha256, sample_sha256());
                    assert!(!info.notes.contains("产物说明"));
                }
                ManifestCheckOutcome::UpToDate => panic!("期望发现新版本"),
            }
        }
    }

    #[test]
    fn evaluate_manifest_returns_up_to_date_for_same_or_older_or_prerelease() {
        for (version, prerelease) in [("0.1.3", false), ("0.1.2", false), ("0.2.0", true)] {
            let manifest = sample_manifest(version, prerelease);
            let outcome = evaluate_manifest(
                &manifest,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some("x64"),
            )
            .expect("比较不应报错");
            assert_eq!(outcome, ManifestCheckOutcome::UpToDate);
        }
    }

    #[test]
    fn evaluate_manifest_ignores_semver_prerelease_even_when_flag_false() {
        let manifest = sample_manifest("0.2.0-beta.1", false);
        let outcome = evaluate_manifest(
            &manifest,
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
        )
        .expect("预发布语义版本比较不应报错");
        assert_eq!(
            outcome,
            ManifestCheckOutcome::UpToDate,
            "即使 prerelease 标志为 false，semver 预发布版本号也必须按非稳定版忽略"
        );
    }

    #[test]
    fn evaluate_manifest_rejects_unsupported_schema_version_or_non_https_release_url() {
        let mut bad_schema = sample_manifest("0.2.0", false);
        bad_schema.schema_version = 2;
        assert!(
            evaluate_manifest(
                &bad_schema,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some("x64"),
            )
            .is_err()
        );

        for bad_url in [
            "http://github.com/1gcat/Hare/releases/tag/v0.2.0",
            "file:///C:/evil.exe",
            "javascript:alert(1)",
        ] {
            let mut bad_release = sample_manifest("0.2.0", false);
            bad_release.release_url = bad_url.to_string();
            assert!(
                evaluate_manifest(
                    &bad_release,
                    "0.1.3",
                    InstallKind::WindowsInstaller,
                    Some("x64"),
                )
                .is_err(),
                "非法 release_url={bad_url} 应被拒绝"
            );
        }
    }

    #[test]
    fn evaluate_manifest_degrades_installer_asset_on_bad_name_hash_or_scheme() {
        // 1. 文件名路径穿越
        let mut bad_name = sample_manifest("0.2.0", false);
        bad_name
            .assets
            .get_mut("windows-x64-installer")
            .unwrap()
            .name = "../evil.exe".to_string();
        assert!(matches!(
            evaluate_manifest(&bad_name, "0.1.3", InstallKind::WindowsInstaller, Some("x64"))
                .unwrap(),
            ManifestCheckOutcome::Available(info) if info.installer_asset.is_none()
        ));

        // 2. sha256 非法
        let mut bad_hash = sample_manifest("0.2.0", false);
        bad_hash
            .assets
            .get_mut("windows-x64-installer")
            .unwrap()
            .sha256 = "not-a-sha256".to_string();
        assert!(matches!(
            evaluate_manifest(&bad_hash, "0.1.3", InstallKind::WindowsInstaller, Some("x64"))
                .unwrap(),
            ManifestCheckOutcome::Available(info) if info.installer_asset.is_none()
        ));

        // 3. 下载链接非 HTTPS
        let mut bad_url = sample_manifest("0.2.0", false);
        bad_url.assets.get_mut("windows-x64-installer").unwrap().url =
            "http://example.com/Hare-0.2.0-windows-x64-setup.exe".to_string();
        assert!(matches!(
            evaluate_manifest(&bad_url, "0.1.3", InstallKind::WindowsInstaller, Some("x64"))
                .unwrap(),
            ManifestCheckOutcome::Available(info) if info.installer_asset.is_none()
        ));

        // 4. size 为 0
        let mut zero_size = sample_manifest("0.2.0", false);
        zero_size
            .assets
            .get_mut("windows-x64-installer")
            .unwrap()
            .size = 0;
        assert!(matches!(
            evaluate_manifest(
                &zero_size,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some("x64")
            )
            .unwrap(),
            ManifestCheckOutcome::Available(info) if info.installer_asset.is_none()
        ));

        // 5. 架构缺失
        let manifest = sample_manifest("0.2.0", false);
        assert!(matches!(
            evaluate_manifest(&manifest, "0.1.3", InstallKind::WindowsInstaller, None).unwrap(),
            ManifestCheckOutcome::Available(info) if info.installer_asset.is_none()
        ));
    }

    #[test]
    fn evaluate_manifest_leaves_installer_asset_none_for_portable_and_linux() {
        let manifest = sample_manifest("0.2.0", false);
        for kind in [
            InstallKind::WindowsPortable,
            InstallKind::LinuxStandard,
            InstallKind::LinuxPortable,
        ] {
            let outcome = evaluate_manifest(&manifest, "0.1.3", kind, Some("x64"))
                .expect("便携版与 Linux 应正常解析新版");
            match outcome {
                ManifestCheckOutcome::Available(info) => {
                    assert!(info.installer_asset.is_none());
                }
                ManifestCheckOutcome::UpToDate => panic!("期望发现新版本"),
            }
        }
    }

    #[test]
    fn trim_release_notes_strips_artifact_section_and_caps_length() {
        let raw = "## 更新记录\n- A\n- B\n\n## 产物说明\n### Windows\n- setup.exe\n";
        let trimmed = trim_release_notes(raw);
        assert!(trimmed.contains("- A"));
        assert!(!trimmed.contains("产物说明"));

        let huge = "a".repeat(3000);
        let capped = trim_release_notes(&huge);
        assert!(capped.chars().count() <= 1605);
    }

    #[tokio::test]
    async fn fetch_latest_manifest_falls_back_across_endpoints_and_reports_404() {
        let manifest_json = serde_json::to_string(&sample_manifest("0.2.0", false)).unwrap();
        let app = Router::new()
            .route("/fail", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .route("/notfound", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/ok",
                get({
                    let body = manifest_json.clone();
                    move || async move { body }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let endpoints = vec![format!("http://{addr}/fail"), format!("http://{addr}/ok")];
        let fetched = fetch_latest_manifest(&client, &endpoints, "0.1.3")
            .await
            .expect("端点 1 失败后应成功回退到端点 2");
        assert_eq!(fetched.version, "0.2.0");

        let only_404 = vec![format!("http://{addr}/notfound")];
        let err = fetch_latest_manifest(&client, &only_404, "0.1.3")
            .await
            .expect_err("全 404 应返回错误");
        assert!(err.contains("404"), "错误信息应包含状态码 404: {err}");

        server.abort();
    }

    /// 回归测试 [M-24]：超过 `MAX_MANIFEST_BYTES` (1 MiB) 的异常清单响应必须被有界读取拦截。
    #[tokio::test]
    async fn fetch_latest_manifest_rejects_oversized_body() {
        let oversized = vec![b' '; MAX_MANIFEST_BYTES + 16];
        let app = Router::new().route(
            "/huge",
            get({
                let oversized = oversized.clone();
                move || async move { oversized }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let err = fetch_latest_manifest(&client, &[format!("http://{addr}/huge")], "0.1.3")
            .await
            .expect_err("超过 1 MiB 的清单响应必须被拒绝");
        assert!(
            err.contains("超过大小上限"),
            "预期体积超限错误，实际: {err}"
        );

        server.abort();
    }
}
