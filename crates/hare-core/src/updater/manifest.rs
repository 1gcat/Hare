//! 静态 `latest.json` 版本清单解析、安全校验与多源并发竞速择优。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use reqwest::redirect;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;

use crate::core::update_channel::UpdateChannel;

use super::{DownloadMirror, InstallKind, InstallerAsset, ReleaseInfo};

/// GitHub Releases 官方静态更新清单地址（走 GitHub 静态下载 CDN，不消耗 GitHub API 限额）。
pub const GITHUB_MANIFEST_URL: &str =
    "https://github.com/1gcat/Hare/releases/latest/download/latest.json";

/// CNB 发版产物镜像仓库路径（`<org>/<repo>`，与 `.github/workflows/release.yml` 保持唯一一致）。
pub const CNB_REPO_SLUG: &str = "0o00o0/Hare";

/// CNB 发版产物镜像静态更新清单地址（免鉴权 Raw 接口，产物全部上传确认后原子更新）。
pub const CNB_MANIFEST_URL: &str = "https://cnb.cool/0o00o0/Hare/-/git/raw/main/latest.json";

/// 支持的清单 schema 版本号。
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// 单个清单端点的 HTTP 请求超时时间。
pub(crate) const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// 并发竞速中首个有效清单到达后等待其余可达源的短宽限窗口。
///
/// 兼顾抗滞后镜像（宽限窗内更高版本胜出、同版本沉淀备用下载源）与弱网/被墙截断（最多多等 800ms）。
pub(crate) const RACE_GRACE_WINDOW: Duration = Duration::from_millis(800);

/// 单个清单端点的 TCP 建连超时时间（在总超时内为死代理直连回退预留时间窗）。
const MANIFEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

/// 允许的最大 HTTP 重定向跳数。
const MAX_REDIRECT_HOPS: usize = 10;

/// 静态更新清单响应体的最大字节上限（1 MiB），防止异常或恶意响应耗尽内存。
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// 展示用更新说明的最大字符数上限。
const MAX_RELEASE_NOTES_CHARS: usize = 1600;

/// 实际命中的软件更新分发源。
///
/// 用于标记清单来源、跨源完整性冲突时的信任锚归属、下载备用源标识以及设置「关于」页展示；
/// 由 `updater` 模块产出并被 `app/src/settings/about.rs` 消费。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpdateSource {
    /// GitHub Releases 官方发布源（跨源完整性冲突时的最终信任锚）。
    Github,
    /// CNB 国内发版产物镜像（`0o00o0/Hare`）。
    Cnb,
}

impl UpdateSource {
    /// 返回面向日志与错误聚合的简洁源名称。
    ///
    /// 返回：固定短名称（`"GitHub"` / `"CNB"`）。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Cnb => "CNB",
        }
    }
}

/// 单个待竞速的更新清单端点描述。
///
/// 仅在 `updater` 模块内部与单测中用于构造待竞速端点列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEndpoint {
    /// 该端点所属分发源。
    pub source: UpdateSource,
    /// 静态 `latest.json` 地址。
    pub url: String,
}

/// 按用户选择的更新通道解析待请求的清单端点列表。
///
/// 参数：`channel` - 运行时更新通道策略。
/// 返回：`Auto` 返回 CNB 与 GitHub 双端点供并发竞速；锁定单通道时仅返回对应单一端点。
pub fn endpoints_for_channel(channel: UpdateChannel) -> Vec<ManifestEndpoint> {
    match channel {
        UpdateChannel::Auto => vec![
            ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: CNB_MANIFEST_URL.to_string(),
            },
            ManifestEndpoint {
                source: UpdateSource::Github,
                url: GITHUB_MANIFEST_URL.to_string(),
            },
        ],
        UpdateChannel::Cnb => vec![ManifestEndpoint {
            source: UpdateSource::Cnb,
            url: CNB_MANIFEST_URL.to_string(),
        }],
        UpdateChannel::Github => vec![ManifestEndpoint {
            source: UpdateSource::Github,
            url: GITHUB_MANIFEST_URL.to_string(),
        }],
    }
}

/// 静态 `latest.json` 中的单个产物条目。
///
/// 反序列化自 `.github/workflows/release.yml` 与 `.github/scripts/generate_manifest.py` 生成的清单 JSON。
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
///
/// GitHub 与 CNB 共享同一 schema，仅各源清单内的 `release_url` 与 `assets.*.url` 指向各自域名。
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
    /// 发布页网页地址（GitHub Release 或 CNB Release）。
    pub release_url: String,
    /// 发布说明正文。
    #[serde(default)]
    pub notes: String,
    /// 各平台与形态产物索引（如 `windows-x64-installer`）。
    #[serde(default)]
    pub assets: HashMap<String, ManifestAsset>,
}

/// 对静态清单完成版本比较与资产解析后的判定结果。
///
/// 由 `evaluate_manifest` 与并发竞速裁决函数产出，供 `UpdateManager` 驱动状态机转换。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestCheckOutcome {
    /// 当前版本不低于最新稳定版（或远端为预发布版）。
    UpToDate {
        /// 本次确认已最新的响应源。
        source: UpdateSource,
    },
    /// 检测到更高稳定版本。
    Available(Box<ReleaseInfo>),
}

/// 清单并发竞速失败原因（仅限 `updater` 模块内部使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RaceError {
    /// 检查任务被通道切换等外部动作取消。
    Cancelled,
    /// 所有候选端点均请求或校验失败，携带聚合后的可读错误说明。
    AllFailed(String),
}

/// 单个端点完成拉取与评估后的结构化候选（仅限本文件内竞速裁决使用）。
#[derive(Debug, Clone)]
struct EvaluatedCandidate {
    /// 候选来源。
    source: UpdateSource,
    /// 从发起请求到完成校验的总耗时。
    elapsed: Duration,
    /// 评估得到的有效结果（已最新或发现新版）。
    evaluation: CandidateEvaluation,
}

/// 单个候选的评估形态（仅限本文件内使用）。
#[derive(Debug, Clone)]
enum CandidateEvaluation {
    /// 当前版本不低于远端稳定版（或远端为预发布版）。
    UpToDate,
    /// 远端存在更高稳定版本。
    Available {
        /// 解析后的语义版本号（用于多源间版本比较）。
        version: semver::Version,
        /// 已通过安全校验的发布信息。
        release: Box<ReleaseInfo>,
    },
}

/// 并发工作协程回传给主竞速循环的消息（仅限本文件内使用）。
struct RaceWorkerMessage {
    /// 该工作协程对应的分发源。
    source: UpdateSource,
    /// 请求与评估结果。
    result: Result<EvaluatedCandidate, String>,
}

/// 生成预期 Windows 安装包文件名。
///
/// 参数：`version` - 规范化语义版本号；`arch` - 架构标识（`x64` / `arm64`）。
/// 返回：形如 `Hare-0.1.4-windows-x64-setup.exe` 的精确文件名。
pub fn expected_windows_installer_name(version: &str, arch: &str) -> String {
    format!("Hare-{version}-windows-{arch}-setup.exe")
}

/// 判断主机名是否属于受信任的官方发布或镜像域名。
///
/// 参数：`host` - URL 解析得到的主机名。
/// 返回：仅当命中 GitHub 发布域名或 CNB 平台域名（含 `asset.cnb.cool` 等 `*.cnb.cool` 子域）时返回 `true`。
pub(crate) fn is_trusted_update_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "cnb.cool"
    ) || (lower.ends_with(".cnb.cool") && lower.len() > ".cnb.cool".len())
}

/// 校验 URL 是否合法、无内嵌凭据且仅指向受信任协议与主机。
///
/// 参数：`raw` - 待校验 URL；`allow_loopback_http` - 仅测试桩允许本地回环 `http://127.0.0.1` / `localhost` / `[::1]`。
/// 返回：通过全部校验返回 `true`，否则返回 `false`。
pub(crate) fn is_allowed_url(raw: &str, allow_loopback_http: bool) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    match parsed.scheme() {
        "https" => parsed.host_str().is_some_and(is_trusted_update_host),
        "http" if allow_loopback_http => {
            matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        }
        _ => false,
    }
}

/// 更新器成对 HTTP 客户端（主客户端 + 可选直连回退客户端）。
///
/// 仅在 `updater` 模块内部按次构造与传递：每次检查更新或下载安装包时实时构建，
/// 确保动态感知系统代理变更且不复用陈旧连接池；当系统代理不可达（如代理已退出但注册表残留）时，
/// 经 `direct_fallback` 回退直连。
#[derive(Clone)]
pub(crate) struct UpdateHttpClients {
    /// 主 HTTP 客户端（生产环境跟随当前系统代理与环境变量）。
    pub(crate) primary: reqwest::Client,
    /// 可选直连回退客户端（禁用系统代理，仍强制 HTTPS 与严格重定向白名单；仅主客户端建连失败时使用）。
    pub(crate) direct_fallback: Option<reqwest::Client>,
}

impl UpdateHttpClients {
    /// 按运行模式实时构造一对更新器 HTTP 客户端。
    ///
    /// 参数：`allow_loopback_http` - 生产恒为 `false`（主客户端跟随系统代理并附带 `no_proxy` 直连回退）；
    ///       测试桩为 `true`（关闭系统代理避免开发机本机代理劫持回环地址）。
    /// 返回：带严格重定向白名单与安全策略的 `UpdateHttpClients`。
    pub(crate) fn build(allow_loopback_http: bool) -> Self {
        if allow_loopback_http {
            Self {
                primary: build_update_http_client_with_options(true, false, None),
                direct_fallback: None,
            }
        } else {
            Self {
                primary: build_update_http_client_with_options(
                    false,
                    true,
                    Some(MANIFEST_CONNECT_TIMEOUT),
                ),
                direct_fallback: Some(build_update_http_client_with_options(
                    false,
                    false,
                    Some(MANIFEST_CONNECT_TIMEOUT),
                )),
            }
        }
    }

    /// 构造无直连回退的单客户端包装（仅供测试覆盖或自定义客户端场景使用）。
    ///
    /// 参数：`primary` - 主 `reqwest::Client`。
    /// 返回：仅含主客户端的 `UpdateHttpClients`。
    #[cfg(test)]
    pub(crate) fn single(primary: reqwest::Client) -> Self {
        Self {
            primary,
            direct_fallback: None,
        }
    }
}

/// 构造更新器 HTTP 客户端的统一内部工厂（支持按需开关系统代理与建连超时）。
///
/// 参数：`allow_loopback_http` - 是否允许本地回环明文 HTTP 测试桩；
///       `use_system_proxy` - 为 `true` 时实时读取当前系统代理/环境变量，为 `false` 时显式 `no_proxy()` 直连；
///       `connect_timeout` - 可选 TCP 建连超时。
/// 返回：配置完成的 `reqwest::Client`。
pub(crate) fn build_update_http_client_with_options(
    allow_loopback_http: bool,
    use_system_proxy: bool,
    connect_timeout: Option<Duration>,
) -> reqwest::Client {
    crate::ensure_rustls_ring_provider();
    let policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECT_HOPS {
            return attempt.error("更新请求重定向次数过多");
        }
        if !is_allowed_url(attempt.url().as_str(), allow_loopback_http) {
            let bad_url = attempt.url().to_string();
            return attempt.error(format!("更新重定向目标不受信任: {bad_url}"));
        }
        attempt.follow()
    });
    let mut builder = reqwest::Client::builder().redirect(policy);
    if !allow_loopback_http {
        builder = builder.https_only(true);
    }
    if !use_system_proxy {
        builder = builder.no_proxy();
    }
    if let Some(timeout) = connect_timeout {
        builder = builder.connect_timeout(timeout);
    }
    builder
        .build()
        .expect("build update reqwest client with strict redirect policy")
}

/// 判断主客户端失败是否应触发直连（`no_proxy`）回退。
///
/// 仅针对非 DNS 的连接阶段失败（如已关闭的本机代理端口拒绝连接或代理节点建连超时）触发回退；
/// 重定向安全拦截、协议策略拒绝、HTTP 状态码与响应体错误绝不触发回退。
/// 参数：`err` - 主客户端返回的 `reqwest::Error`。
/// 返回：满足直连回退条件返回 `true`，否则返回 `false`。
pub(crate) fn should_retry_direct_without_proxy(err: &reqwest::Error) -> bool {
    err.is_connect() && !err.is_dns()
}

/// 格式化 `reqwest::Error` 供日志与界面提示使用：展开底层 `source()` 链以保留真实网络/代理/重定向原因。
///
/// 参数：`err` - `reqwest` 返回的网络或重定向错误。
/// 返回：包含完整根因链的可读错误描述（最多展开 8 层并去重）。
pub(crate) fn format_reqwest_error(err: &reqwest::Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut current = std::error::Error::source(err);
    let mut depth = 0_usize;
    while let Some(source) = current
        && depth < 8
    {
        let text = source.to_string();
        let trimmed = text.trim();
        if !trimmed.is_empty() && !parts.iter().any(|existing| existing.contains(trimmed)) {
            parts.push(trimmed.to_string());
        }
        current = source.source();
        depth += 1;
    }
    parts.join(": ")
}

/// 校验字符串是否为合法的 64 位十六进制 SHA-256 摘要。
///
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
///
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
///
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
///
/// 参数：`manifest` - 已反序列化的清单；`source` - 该清单所属分发源；`current_version` - 当前运行版本；
///       `install_kind` - 当前发行形态；`arch_label` - 当前架构标识（`x64` / `arm64` / `None`）。
/// 返回：`UpToDate` 或 `Available(ReleaseInfo)`；清单 schema/版本/release_url 非法时返回 `Err`。
pub fn evaluate_manifest(
    manifest: &UpdateManifest,
    source: UpdateSource,
    current_version: &str,
    install_kind: InstallKind,
    arch_label: Option<&str>,
) -> Result<ManifestCheckOutcome, String> {
    match evaluate_manifest_candidate(
        manifest,
        source,
        current_version,
        install_kind,
        arch_label,
        false,
    )? {
        CandidateEvaluation::UpToDate => Ok(ManifestCheckOutcome::UpToDate { source }),
        CandidateEvaluation::Available { release, .. } => {
            Ok(ManifestCheckOutcome::Available(release))
        }
    }
}

/// 内部可配置 URL 策略的清单评估入口（供并发竞速与单测使用，生产路径固定 `allow_loopback_http = false`）。
///
/// 参数：`manifest` - 反序列化清单；`source` - 清单来源；`current_version` - 当前运行版本；
///       `install_kind` - 发行形态；`arch_label` - 架构标签；`allow_loopback_http` - 是否放行本地测试桩。
/// 返回：结构化评估结果；schema/版本/发布页链接非法时返回中文错误。
fn evaluate_manifest_candidate(
    manifest: &UpdateManifest,
    source: UpdateSource,
    current_version: &str,
    install_kind: InstallKind,
    arch_label: Option<&str>,
    allow_loopback_http: bool,
) -> Result<CandidateEvaluation, String> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(format!(
            "不支持的更新清单版本: {}（期望 {}）",
            manifest.schema_version, MANIFEST_SCHEMA_VERSION
        ));
    }

    let current = parse_semver(current_version)?;
    let latest = parse_semver(&manifest.version)?;
    if manifest.prerelease || !latest.pre.is_empty() || latest <= current {
        return Ok(CandidateEvaluation::UpToDate);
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
            source,
            &normalized_version,
            install_kind,
            arch_label,
            allow_loopback_http,
        )
    } else {
        None
    };

    Ok(CandidateEvaluation::Available {
        version: latest,
        release: Box::new(ReleaseInfo {
            version: normalized_version,
            tag_name,
            source,
            release_url: manifest.release_url.trim().to_string(),
            published_at: manifest
                .published_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            notes: trim_release_notes(&manifest.notes),
            installer_asset,
        }),
    })
}

/// 从清单中严格校验并提取 Windows 安装包资产；任一安全或完整性字段不合规均降级返回 `None`。
///
/// 参数：`manifest` - 清单对象；`source` - 清单来源；`normalized_version` - 规范化版本号；
///       `install_kind` - 发行形态；`arch_label` - 架构标签；`allow_loopback_http` - 测试桩策略。
/// 返回：校验通过返回带单一源 URL 的 `InstallerAsset`，否则返回 `None`。
fn resolve_windows_installer_asset(
    manifest: &UpdateManifest,
    source: UpdateSource,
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
            source = source.display_name(),
            asset_key = %key,
            actual = %asset.name,
            expected = %expected_name,
            "安装包文件名与预期模板不符，已降级为手动下载"
        );
        return None;
    }
    if asset.size == 0 {
        warn!(
            source = source.display_name(),
            asset_key = %key,
            "安装包大小字段为 0，已降级为手动下载"
        );
        return None;
    }
    let Some(sha256) = normalize_sha256_hex(&asset.sha256) else {
        warn!(
            source = source.display_name(),
            asset_key = %key,
            "安装包 SHA-256 摘要格式无效，已降级为手动下载"
        );
        return None;
    };
    if !is_allowed_url(&asset.url, allow_loopback_http) {
        warn!(
            source = source.display_name(),
            asset_key = %key,
            url = %asset.url,
            "安装包下载链接协议或域名不受信任，已降级为手动下载"
        );
        return None;
    }
    Some(InstallerAsset {
        name: asset.name.clone(),
        download_urls: vec![DownloadMirror {
            source,
            url: asset.url.trim().to_string(),
        }],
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

/// 向单个清单端点发起带超时、取消保护与死代理直连回退的 HTTP GET 并解析 `UpdateManifest`。
///
/// 参数：`clients` - 当次检查构建的 HTTP 客户端对；`endpoint` - 目标端点；`current_version` - 当前版本（写入 User-Agent）；
///       `request_timeout` - 单端点总超时；`cancel` - 取消令牌。
/// 返回：反序列化成功的 `UpdateManifest`；取消、超时、非 2xx、超限或解析失败时返回中文错误。
async fn fetch_single_manifest(
    clients: &UpdateHttpClients,
    endpoint: &ManifestEndpoint,
    current_version: &str,
    request_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<UpdateManifest, String> {
    let user_agent = format!("Hare/{current_version}");
    let started = Instant::now();
    let request_fut = clients
        .primary
        .get(&endpoint.url)
        .header(reqwest::header::USER_AGENT, &user_agent)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(request_timeout)
        .send();

    let response = tokio::select! {
        _ = cancel.cancelled() => return Err("请求已取消".to_string()),
        res = tokio::time::timeout(request_timeout, request_fut) => {
            match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(err)) => {
                    let detail = format_reqwest_error(&err);
                    if let Some(direct) = clients.direct_fallback.as_ref()
                        && should_retry_direct_without_proxy(&err)
                        && let Some(remaining) = request_timeout.checked_sub(started.elapsed())
                        && !remaining.is_zero()
                    {
                        warn!(
                            source = endpoint.source.display_name(),
                            endpoint = %endpoint.url,
                            error = %detail,
                            "主客户端连接更新清单失败，尝试绕过系统代理直连回退"
                        );
                        let direct_fut = direct
                            .get(&endpoint.url)
                            .header(reqwest::header::USER_AGENT, &user_agent)
                            .header(reqwest::header::ACCEPT, "application/json")
                            .timeout(remaining)
                            .send();
                        match tokio::select! {
                            _ = cancel.cancelled() => return Err("请求已取消".to_string()),
                            direct_res = tokio::time::timeout(remaining, direct_fut) => direct_res,
                        } {
                            Ok(Ok(resp)) => resp,
                            Ok(Err(direct_err)) => {
                                let direct_detail = format_reqwest_error(&direct_err);
                                warn!(
                                    source = endpoint.source.display_name(),
                                    endpoint = %endpoint.url,
                                    error = %direct_detail,
                                    "直连回退请求更新清单仍失败"
                                );
                                return Err(format!("网络请求失败: {direct_detail}"));
                            }
                            Err(_) => {
                                warn!(
                                    source = endpoint.source.display_name(),
                                    endpoint = %endpoint.url,
                                    "直连回退请求更新清单超时"
                                );
                                return Err("网络请求超时".to_string());
                            }
                        }
                    } else {
                        warn!(source = endpoint.source.display_name(), endpoint = %endpoint.url, error = %detail, "请求更新清单失败");
                        return Err(format!("网络请求失败: {detail}"));
                    }
                }
                Err(_) => {
                    warn!(source = endpoint.source.display_name(), endpoint = %endpoint.url, "请求更新清单超时");
                    return Err("网络请求超时".to_string());
                }
            }
        }
    };

    let status = response.status();
    if !status.is_success() {
        warn!(source = endpoint.source.display_name(), endpoint = %endpoint.url, status = %status, "更新清单返回非成功状态码");
        return Err(format!("服务器返回异常状态: HTTP {}", status.as_u16()));
    }

    let body = tokio::select! {
        _ = cancel.cancelled() => return Err("请求已取消".to_string()),
        res = tokio::time::timeout(
            request_timeout,
            read_bounded_manifest_bytes(response, MAX_MANIFEST_BYTES),
        ) => {
            match res {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(err)) => {
                    warn!(source = endpoint.source.display_name(), endpoint = %endpoint.url, error = %err, "读取更新清单响应失败");
                    return Err(err);
                }
                Err(_) => {
                    warn!(source = endpoint.source.display_name(), endpoint = %endpoint.url, "读取更新清单响应超时");
                    return Err("读取更新清单响应超时".to_string());
                }
            }
        }
    };

    serde_json::from_slice::<UpdateManifest>(&body).map_err(|err| {
        warn!(source = endpoint.source.display_name(), endpoint = %endpoint.url, error = %err, "解析更新清单 JSON 失败");
        format!("解析更新清单失败: {err}")
    })
}

/// 并发竞速拉取与评估的上下文参数（仅限 `updater` 模块内部使用）。
pub(crate) struct RaceConfig<'a> {
    /// 当前运行版本（写入 User-Agent 并用于 semver 比较）。
    pub(crate) current_version: &'a str,
    /// 当前发行形态（决定是否提取 Windows 自动安装包资产）。
    pub(crate) install_kind: InstallKind,
    /// 当前发布架构标签（`x64` / `arm64` / `None`）。
    pub(crate) arch_label: Option<&'a str>,
    /// 仅测试桩允许本地回环 HTTP 地址，生产恒为 `false`。
    pub(crate) allow_loopback_http: bool,
    /// 单个清单端点的最大请求超时时间。
    pub(crate) request_timeout: Duration,
    /// 首个有效候选到达后等待其余在途源的短宽限窗口。
    pub(crate) grace_window: Duration,
}

/// 并发竞速拉取并评估全部候选清单端点，按“短宽限窗 + 版本优先 + 延迟优先 + 跨源校验”选出最优结果。
///
/// 算法行为：
/// 1. 所有候选端点同时并发请求；单个端点若为 500/超时/脏 JSON/不安全 URL 则视为无效，不触发宽限窗。
/// 2. 首个**有效**候选到达后，若仍有其他端点在途，则开启 `grace_window` 宽限窗等待其余可达源返回；
///    所有端点提前全部落定则立刻结束，窗满则取消剩余滞后/被墙请求。
/// 3. 收集到的有效候选交由 `select_best_candidate` 裁决：高版本优先、同版本延迟优先、跨源 SHA-256 互验并沉淀备用源。
///
/// 参数：`clients` - 当次检查构建的 HTTP 客户端对；`endpoints` - 候选端点列表；`config` - 竞速评估上下文；`cancel` - 外部取消令牌。
/// 返回：最优 `ManifestCheckOutcome`；取消返回 `RaceError::Cancelled`，全部失败返回聚合错误 `RaceError::AllFailed`。
pub(crate) async fn race_and_evaluate_manifests(
    clients: &UpdateHttpClients,
    endpoints: &[ManifestEndpoint],
    config: &RaceConfig<'_>,
    cancel: &CancellationToken,
) -> Result<ManifestCheckOutcome, RaceError> {
    if endpoints.is_empty() {
        return Err(RaceError::AllFailed("未配置可用的更新清单地址".to_string()));
    }
    if cancel.is_cancelled() {
        return Err(RaceError::Cancelled);
    }

    let race_cancel = cancel.child_token();
    let (tx, mut rx) = mpsc::unbounded_channel::<RaceWorkerMessage>();

    for endpoint in endpoints {
        let clients = clients.clone();
        let endpoint = endpoint.clone();
        let current_version = config.current_version.to_string();
        let install_kind = config.install_kind;
        let arch_label = config.arch_label.map(str::to_string);
        let allow_loopback_http = config.allow_loopback_http;
        let request_timeout = config.request_timeout;
        let task_cancel = race_cancel.clone();
        let tx = tx.clone();

        crate::runtime::spawn(async move {
            let started = Instant::now();
            let result = match fetch_single_manifest(
                &clients,
                &endpoint,
                &current_version,
                request_timeout,
                &task_cancel,
            )
            .await
            {
                Ok(manifest) => evaluate_manifest_candidate(
                    &manifest,
                    endpoint.source,
                    &current_version,
                    install_kind,
                    arch_label.as_deref(),
                    allow_loopback_http,
                )
                .map(|evaluation| EvaluatedCandidate {
                    source: endpoint.source,
                    elapsed: started.elapsed(),
                    evaluation,
                }),
                Err(err) => Err(err),
            };
            let _ = tx.send(RaceWorkerMessage {
                source: endpoint.source,
                result,
            });
        });
    }
    drop(tx);

    let mut remaining = endpoints.len();
    let mut valid_candidates = Vec::with_capacity(endpoints.len());
    let mut errors = Vec::new();
    let mut grace_deadline: Option<tokio::time::Instant> = None;

    while remaining > 0 {
        let received = if let Some(deadline) = grace_deadline {
            tokio::select! {
                _ = cancel.cancelled() => {
                    race_cancel.cancel();
                    return Err(RaceError::Cancelled);
                }
                msg = rx.recv() => msg,
                _ = tokio::time::sleep_until(deadline) => {
                    debug!(
                        settled = valid_candidates.len(),
                        pending = remaining,
                        "竞速短宽限窗口到期，中止剩余较慢清单请求"
                    );
                    break;
                }
            }
        } else {
            tokio::select! {
                _ = cancel.cancelled() => {
                    race_cancel.cancel();
                    return Err(RaceError::Cancelled);
                }
                msg = rx.recv() => msg,
            }
        };

        let Some(msg) = received else {
            break;
        };
        remaining = remaining.saturating_sub(1);
        match msg.result {
            Ok(candidate) => {
                debug!(
                    source = candidate.source.display_name(),
                    elapsed_ms = candidate.elapsed.as_millis(),
                    "更新清单候选到达并通过校验"
                );
                valid_candidates.push(candidate);
                if grace_deadline.is_none() && remaining > 0 {
                    grace_deadline = Some(tokio::time::Instant::now() + config.grace_window);
                }
            }
            Err(err) => {
                errors.push((msg.source, err));
            }
        }
    }

    race_cancel.cancel();

    if cancel.is_cancelled() {
        return Err(RaceError::Cancelled);
    }

    select_best_candidate(valid_candidates, errors, config.install_kind)
        .map_err(RaceError::AllFailed)
}

/// 候选排序键：优先耗时更短；耗时一致时固定 GitHub 优先以保证结果确定性。
fn candidate_latency_order(a: &EvaluatedCandidate, b: &EvaluatedCandidate) -> std::cmp::Ordering {
    a.elapsed.cmp(&b.elapsed).then_with(|| {
        let rank = |s: UpdateSource| match s {
            UpdateSource::Github => 0_u8,
            UpdateSource::Cnb => 1_u8,
        };
        rank(a.source).cmp(&rank(b.source))
    })
}

/// 对已收集的有效竞速候选执行确定性裁决：高版本优先、同版本延迟优先、跨源 SHA-256 互验并合并备用下载源。
///
/// 参数：`valid_candidates` - 通过安全校验的候选列表；`errors` - 失败端点的源与错误说明；
///       `install_kind` - 当前发行形态（决定是否优先选择具备有效安装包的候选）。
/// 返回：最优 `ManifestCheckOutcome`；无任何有效候选时返回聚合错误说明。
fn select_best_candidate(
    valid_candidates: Vec<EvaluatedCandidate>,
    errors: Vec<(UpdateSource, String)>,
    install_kind: InstallKind,
) -> Result<ManifestCheckOutcome, String> {
    if valid_candidates.is_empty() {
        if errors.len() == 1 {
            return Err(errors.into_iter().next().unwrap().1);
        }
        let summary = errors
            .into_iter()
            .map(|(source, err)| format!("{}: {}", source.display_name(), err))
            .collect::<Vec<_>>()
            .join("；");
        return Err(if summary.is_empty() {
            "所有更新源均不可用".to_string()
        } else {
            summary
        });
    }

    let mut available_candidates: Vec<(semver::Version, ReleaseInfo, Duration, UpdateSource)> =
        Vec::new();
    let mut up_to_date_candidates: Vec<&EvaluatedCandidate> = Vec::new();

    for candidate in &valid_candidates {
        match &candidate.evaluation {
            CandidateEvaluation::Available { version, release } => {
                available_candidates.push((
                    version.clone(),
                    (**release).clone(),
                    candidate.elapsed,
                    candidate.source,
                ));
            }
            CandidateEvaluation::UpToDate => {
                up_to_date_candidates.push(candidate);
            }
        }
    }

    if available_candidates.is_empty() {
        up_to_date_candidates.sort_by(|a, b| candidate_latency_order(a, b));
        return Ok(ManifestCheckOutcome::UpToDate {
            source: up_to_date_candidates[0].source,
        });
    }

    // 1. 语义版本优先：消除滞后镜像遮蔽新版的问题。
    let max_version = available_candidates
        .iter()
        .map(|(v, _, _, _)| v)
        .max()
        .expect("available_candidates is non-empty")
        .clone();

    let mut top: Vec<(ReleaseInfo, Duration, UpdateSource)> = available_candidates
        .into_iter()
        .filter(|(v, _, _, _)| *v == max_version)
        .map(|(_, release, elapsed, source)| (release, elapsed, source))
        .collect();

    // 若当前形态支持自动安装且部分候选携带合法安装包资产，优先在有合法资产的候选中择优，
    // 防止某镜像缺失资产条目导致降级手动下载。
    if install_kind.supports_auto_install()
        && top.iter().any(|(r, _, _)| r.installer_asset.is_some())
    {
        top.retain(|(r, _, _)| r.installer_asset.is_some());
    }

    // 2. 同版本按实测响应耗时升序排序（耗时一致时 GitHub 优先保证确定性）。
    top.sort_by(|(_, elapsed_a, source_a), (_, elapsed_b, source_b)| {
        elapsed_a.cmp(elapsed_b).then_with(|| {
            let rank = |s: UpdateSource| match s {
                UpdateSource::Github => 0_u8,
                UpdateSource::Cnb => 1_u8,
            };
            rank(*source_a).cmp(&rank(*source_b))
        })
    });

    // 3. 跨源完整性互验：同版本多源均含安装包时核对 (name, size, sha256) 是否一致。
    let assets_with_meta: Vec<(&InstallerAsset, UpdateSource)> = top
        .iter()
        .filter_map(|(r, _, s)| r.installer_asset.as_ref().map(|a| (a, *s)))
        .collect();

    if assets_with_meta.len() > 1 {
        let first = assets_with_meta[0].0;
        let all_match = assets_with_meta.iter().skip(1).all(|(other, _)| {
            other.name == first.name
                && other.size == first.size
                && other.sha256.eq_ignore_ascii_case(&first.sha256)
        });

        if all_match {
            // 校验一致：以最快源为主源，按竞速顺序合并去重所有源的下载地址供下载阶段自动故障转移。
            let mut merged_urls = Vec::new();
            for (release, _, _) in &top {
                if let Some(asset) = &release.installer_asset {
                    for mirror in &asset.download_urls {
                        if !merged_urls
                            .iter()
                            .any(|m: &DownloadMirror| m.url == mirror.url)
                        {
                            merged_urls.push(mirror.clone());
                        }
                    }
                }
            }
            let mut winner = top.into_iter().next().expect("top is non-empty").0;
            if let Some(asset) = winner.installer_asset.as_mut() {
                asset.download_urls = merged_urls;
            }
            return Ok(ManifestCheckOutcome::Available(Box::new(winner)));
        }

        // 发现跨源哈希或体积冲突：记录告警并以官方源 GitHub 为最终信任锚，剔除冲突镜像。
        warn!(
            version = %max_version,
            "多源更新清单对同一版本声明的安装包大小或 SHA-256 不一致，将回落到官方信任锚"
        );
        if let Some((github_release, _, _)) = top
            .into_iter()
            .find(|(_, _, source)| *source == UpdateSource::Github)
        {
            return Ok(ManifestCheckOutcome::Available(Box::new(github_release)));
        }
        // 无 GitHub 锚点时不可盲信任意冲突源，安全降级为无自动安装包。
        return Ok(ManifestCheckOutcome::Available(Box::new(ReleaseInfo {
            installer_asset: None,
            ..*valid_candidates
                .into_iter()
                .find_map(|c| match c.evaluation {
                    CandidateEvaluation::Available { version, release }
                        if version == max_version =>
                    {
                        Some(release)
                    }
                    _ => None,
                })
                .expect("max_version release must exist")
        })));
    }

    let winner = top.into_iter().next().expect("top is non-empty").0;
    Ok(ManifestCheckOutcome::Available(Box::new(winner)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime;
    use crate::updater::InstallKind;
    use axum::{Router, http::StatusCode, response::Redirect, routing::get};
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    fn sample_sha256() -> String {
        "a".repeat(64)
    }

    fn sample_manifest_for(
        source: UpdateSource,
        version: &str,
        prerelease: bool,
    ) -> UpdateManifest {
        let base = match source {
            UpdateSource::Github => "https://github.com/1gcat/Hare/releases",
            UpdateSource::Cnb => "https://cnb.cool/0o00o0/Hare/-/releases",
        };
        let mut assets = HashMap::new();
        assets.insert(
            "windows-x64-installer".to_string(),
            ManifestAsset {
                name: format!("Hare-{version}-windows-x64-setup.exe"),
                url: format!("{base}/download/v{version}/Hare-{version}-windows-x64-setup.exe"),
                size: 1024 * 1024,
                sha256: sample_sha256(),
            },
        );
        assets.insert(
            "windows-arm64-installer".to_string(),
            ManifestAsset {
                name: format!("Hare-{version}-windows-arm64-setup.exe"),
                url: format!("{base}/download/v{version}/Hare-{version}-windows-arm64-setup.exe"),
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
            release_url: format!("{base}/tag/v{version}"),
            notes: "## 更新记录\n- 新功能\n\n## 产物说明\n- 冗余说明".to_string(),
            assets,
        }
    }

    fn sample_manifest(version: &str, prerelease: bool) -> UpdateManifest {
        sample_manifest_for(UpdateSource::Github, version, prerelease)
    }

    #[test]
    fn endpoints_for_channel_maps_all_modes_correctly() {
        let auto = endpoints_for_channel(UpdateChannel::Auto);
        assert_eq!(auto.len(), 2);
        assert!(
            auto.iter()
                .any(|e| e.source == UpdateSource::Cnb && e.url == CNB_MANIFEST_URL)
        );
        assert!(
            auto.iter()
                .any(|e| e.source == UpdateSource::Github && e.url == GITHUB_MANIFEST_URL)
        );

        let cnb = endpoints_for_channel(UpdateChannel::Cnb);
        assert_eq!(cnb.len(), 1);
        assert_eq!(cnb[0].source, UpdateSource::Cnb);
        assert_eq!(cnb[0].url, CNB_MANIFEST_URL);

        let gh = endpoints_for_channel(UpdateChannel::Github);
        assert_eq!(gh.len(), 1);
        assert_eq!(gh[0].source, UpdateSource::Github);
        assert_eq!(gh[0].url, GITHUB_MANIFEST_URL);
    }

    #[test]
    fn url_allowlist_accepts_github_and_cnb_and_rejects_untrusted_hosts() {
        for allowed in [
            "https://github.com/1gcat/Hare/releases/tag/v0.2.0",
            "https://objects.githubusercontent.com/some/path",
            "https://release-assets.githubusercontent.com/some/path",
            "https://cnb.cool/0o00o0/Hare/-/releases/download/v0.2.0/setup.exe",
            "https://asset.cnb.cool/assets/t/abc123",
        ] {
            assert!(
                is_allowed_url(allowed, false),
                "受信任更新地址应放行: {allowed}"
            );
        }

        for rejected in [
            "http://github.com/1gcat/Hare/releases/tag/v0.2.0",
            "https://evil.example/setup.exe",
            "https://notcnb.cool/setup.exe",
            "https://user:pass@cnb.cool/0o00o0/Hare/-/releases/tag/v0.2.0",
            "https://cnb.cool.evil.example/setup.exe",
            "file:///C:/evil.exe",
            "javascript:alert(1)",
        ] {
            assert!(
                !is_allowed_url(rejected, false),
                "非受信任更新地址必须拒绝: {rejected}"
            );
        }
    }

    #[test]
    fn evaluate_manifest_detects_newer_windows_x64_and_arm64_installer() {
        let manifest = sample_manifest("0.2.0", false);
        for arch in ["x64", "arm64"] {
            let outcome = evaluate_manifest(
                &manifest,
                UpdateSource::Github,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some(arch),
            )
            .expect("合法新版清单应解析成功");
            match outcome {
                ManifestCheckOutcome::Available(info) => {
                    assert_eq!(info.version, "0.2.0");
                    assert_eq!(info.tag_name, "v0.2.0");
                    assert_eq!(info.source, UpdateSource::Github);
                    let asset = info
                        .installer_asset
                        .expect("Windows 安装版应命中对应架构安装包");
                    assert_eq!(asset.name, format!("Hare-0.2.0-windows-{arch}-setup.exe"));
                    assert_eq!(asset.sha256, sample_sha256());
                    assert_eq!(asset.download_urls.len(), 1);
                    assert_eq!(asset.download_urls[0].source, UpdateSource::Github);
                    assert!(!info.notes.contains("产物说明"));
                }
                ManifestCheckOutcome::UpToDate { .. } => panic!("期望发现新版本"),
            }
        }
    }

    #[test]
    fn evaluate_manifest_returns_up_to_date_for_same_or_older_or_prerelease() {
        for (version, prerelease) in [("0.1.3", false), ("0.1.2", false), ("0.2.0", true)] {
            let manifest = sample_manifest(version, prerelease);
            let outcome = evaluate_manifest(
                &manifest,
                UpdateSource::Github,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some("x64"),
            )
            .expect("比较不应报错");
            assert_eq!(
                outcome,
                ManifestCheckOutcome::UpToDate {
                    source: UpdateSource::Github
                }
            );
        }
    }

    #[test]
    fn evaluate_manifest_ignores_semver_prerelease_even_when_flag_false() {
        let manifest = sample_manifest("0.2.0-beta.1", false);
        let outcome = evaluate_manifest(
            &manifest,
            UpdateSource::Cnb,
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
        )
        .expect("预发布语义版本比较不应报错");
        assert_eq!(
            outcome,
            ManifestCheckOutcome::UpToDate {
                source: UpdateSource::Cnb
            },
            "即使 prerelease 标志为 false，semver 预发布版本号也必须按非稳定版忽略"
        );
    }

    #[test]
    fn evaluate_manifest_rejects_unsupported_schema_version_or_untrusted_release_url() {
        let mut bad_schema = sample_manifest("0.2.0", false);
        bad_schema.schema_version = 2;
        assert!(
            evaluate_manifest(
                &bad_schema,
                UpdateSource::Github,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some("x64"),
            )
            .is_err()
        );

        for bad_url in [
            "http://github.com/1gcat/Hare/releases/tag/v0.2.0",
            "https://evil.example/releases/tag/v0.2.0",
            "file:///C:/evil.exe",
            "javascript:alert(1)",
        ] {
            let mut bad_release = sample_manifest("0.2.0", false);
            bad_release.release_url = bad_url.to_string();
            assert!(
                evaluate_manifest(
                    &bad_release,
                    UpdateSource::Github,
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
    fn evaluate_manifest_degrades_installer_asset_on_bad_name_hash_or_untrusted_url() {
        // 1. 文件名路径穿越
        let mut bad_name = sample_manifest("0.2.0", false);
        bad_name
            .assets
            .get_mut("windows-x64-installer")
            .unwrap()
            .name = "../evil.exe".to_string();
        assert!(matches!(
            evaluate_manifest(
                &bad_name,
                UpdateSource::Github,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some("x64")
            )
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
            evaluate_manifest(
                &bad_hash,
                UpdateSource::Github,
                "0.1.3",
                InstallKind::WindowsInstaller,
                Some("x64")
            )
            .unwrap(),
            ManifestCheckOutcome::Available(info) if info.installer_asset.is_none()
        ));

        // 3. 下载链接非 HTTPS 或非受信任域名
        for bad_url in [
            "http://github.com/1gcat/Hare/releases/download/v0.2.0/Hare-0.2.0-windows-x64-setup.exe",
            "https://evil.example/Hare-0.2.0-windows-x64-setup.exe",
        ] {
            let mut bad_asset = sample_manifest("0.2.0", false);
            bad_asset
                .assets
                .get_mut("windows-x64-installer")
                .unwrap()
                .url = bad_url.to_string();
            assert!(matches!(
                evaluate_manifest(
                    &bad_asset,
                    UpdateSource::Github,
                    "0.1.3",
                    InstallKind::WindowsInstaller,
                    Some("x64")
                )
                .unwrap(),
                ManifestCheckOutcome::Available(info) if info.installer_asset.is_none()
            ));
        }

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
                UpdateSource::Github,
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
            evaluate_manifest(
                &manifest,
                UpdateSource::Github,
                "0.1.3",
                InstallKind::WindowsInstaller,
                None
            )
            .unwrap(),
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
            let outcome =
                evaluate_manifest(&manifest, UpdateSource::Cnb, "0.1.3", kind, Some("x64"))
                    .expect("便携版与 Linux 应正常解析新版");
            match outcome {
                ManifestCheckOutcome::Available(info) => {
                    assert!(info.installer_asset.is_none());
                    assert_eq!(info.source, UpdateSource::Cnb);
                }
                ManifestCheckOutcome::UpToDate { .. } => panic!("期望发现新版本"),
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
    async fn race_picks_faster_mirror_and_preserves_slower_as_fallback_for_same_version() {
        let cnb_body =
            serde_json::to_string(&sample_manifest_for(UpdateSource::Cnb, "0.2.0", false)).unwrap();
        let gh_body =
            serde_json::to_string(&sample_manifest_for(UpdateSource::Github, "0.2.0", false))
                .unwrap();

        let app = Router::new()
            .route(
                "/cnb.json",
                get({
                    let body = cnb_body.clone();
                    move || async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        body
                    }
                }),
            )
            .route(
                "/gh.json",
                get({
                    let body = gh_body.clone();
                    move || async move {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        body
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let clients = UpdateHttpClients::build(true);
        let endpoints = vec![
            ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: format!("http://{addr}/cnb.json"),
            },
            ManifestEndpoint {
                source: UpdateSource::Github,
                url: format!("http://{addr}/gh.json"),
            },
        ];
        let started = Instant::now();
        let outcome = race_and_evaluate_manifests(
            &clients,
            &endpoints,
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(600),
            },
            &CancellationToken::new(),
        )
        .await
        .expect("同版本双源竞速应成功");

        // 两源都已落定时应立刻提前结束，无需等满 600ms 宽限窗。
        assert!(
            started.elapsed() < Duration::from_millis(450),
            "双源均落定时应提前结束，实际耗时 {:?}",
            started.elapsed()
        );
        match outcome {
            ManifestCheckOutcome::Available(info) => {
                assert_eq!(info.source, UpdateSource::Cnb, "更快的 CNB 应成为主源");
                let asset = info.installer_asset.expect("应包含安装包");
                assert_eq!(asset.download_urls.len(), 2, "同版本慢源应沉淀为备用下载源");
                assert_eq!(asset.download_urls[0].source, UpdateSource::Cnb);
                assert_eq!(asset.download_urls[1].source, UpdateSource::Github);
            }
            ManifestCheckOutcome::UpToDate { .. } => panic!("期望发现新版本"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn race_prefers_higher_version_over_faster_stale_mirror_within_grace_window() {
        let stale_cnb =
            serde_json::to_string(&sample_manifest_for(UpdateSource::Cnb, "0.1.9", false)).unwrap();
        let fresh_gh =
            serde_json::to_string(&sample_manifest_for(UpdateSource::Github, "0.2.0", false))
                .unwrap();

        let app = Router::new()
            .route(
                "/cnb.json",
                get({
                    let body = stale_cnb.clone();
                    move || async move { body }
                }),
            )
            .route(
                "/gh.json",
                get({
                    let body = fresh_gh.clone();
                    move || async move {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        body
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let clients = UpdateHttpClients::build(true);
        let endpoints = vec![
            ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: format!("http://{addr}/cnb.json"),
            },
            ManifestEndpoint {
                source: UpdateSource::Github,
                url: format!("http://{addr}/gh.json"),
            },
        ];
        let outcome = race_and_evaluate_manifests(
            &clients,
            &endpoints,
            &RaceConfig {
                current_version: "0.1.9",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(300),
            },
            &CancellationToken::new(),
        )
        .await
        .expect("滞后镜像不应遮蔽宽限窗内到达的新版本");

        match outcome {
            ManifestCheckOutcome::Available(info) => {
                assert_eq!(info.version, "0.2.0");
                assert_eq!(info.source, UpdateSource::Github);
                let asset = info.installer_asset.expect("应包含新版安装包");
                assert_eq!(asset.download_urls.len(), 1);
                assert_eq!(asset.download_urls[0].source, UpdateSource::Github);
            }
            ManifestCheckOutcome::UpToDate { .. } => {
                panic!("滞后镜像的旧版不应遮蔽新版 0.2.0")
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn race_aborts_blackholed_mirror_after_grace_window() {
        let fast_cnb =
            serde_json::to_string(&sample_manifest_for(UpdateSource::Cnb, "0.2.0", false)).unwrap();

        let app = Router::new()
            .route(
                "/cnb.json",
                get({
                    let body = fast_cnb.clone();
                    move || async move { body }
                }),
            )
            .route(
                "/hang.json",
                get(|| async move {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    StatusCode::OK
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let clients = UpdateHttpClients::build(true);
        let endpoints = vec![
            ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: format!("http://{addr}/cnb.json"),
            },
            ManifestEndpoint {
                source: UpdateSource::Github,
                url: format!("http://{addr}/hang.json"),
            },
        ];
        let started = Instant::now();
        let outcome = race_and_evaluate_manifests(
            &clients,
            &endpoints,
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(120),
            },
            &CancellationToken::new(),
        )
        .await
        .expect("快源成功时应按宽限窗截断黑洞源");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "黑洞源应在宽限窗到期后被截断，实际耗时 {:?}",
            started.elapsed()
        );
        assert!(matches!(
            outcome,
            ManifestCheckOutcome::Available(info) if info.source == UpdateSource::Cnb
        ));
        server.abort();
    }

    #[tokio::test]
    async fn race_resolves_cross_source_sha256_conflict_in_favor_of_github() {
        let mut tampered_cnb = sample_manifest_for(UpdateSource::Cnb, "0.2.0", false);
        tampered_cnb
            .assets
            .get_mut("windows-x64-installer")
            .unwrap()
            .sha256 = "f".repeat(64);
        let official_gh = sample_manifest_for(UpdateSource::Github, "0.2.0", false);

        let cnb_body = serde_json::to_string(&tampered_cnb).unwrap();
        let gh_body = serde_json::to_string(&official_gh).unwrap();

        let app = Router::new()
            .route(
                "/cnb.json",
                get({
                    let body = cnb_body.clone();
                    move || async move { body }
                }),
            )
            .route(
                "/gh.json",
                get({
                    let body = gh_body.clone();
                    move || async move {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        body
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let clients = UpdateHttpClients::build(true);
        let endpoints = vec![
            ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: format!("http://{addr}/cnb.json"),
            },
            ManifestEndpoint {
                source: UpdateSource::Github,
                url: format!("http://{addr}/gh.json"),
            },
        ];
        let outcome = race_and_evaluate_manifests(
            &clients,
            &endpoints,
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(300),
            },
            &CancellationToken::new(),
        )
        .await
        .expect("跨源冲突时应回落到 GitHub 官方锚点");

        match outcome {
            ManifestCheckOutcome::Available(info) => {
                assert_eq!(info.source, UpdateSource::Github);
                let asset = info.installer_asset.expect("应保留官方安装包");
                assert_eq!(asset.sha256, sample_sha256());
                assert_eq!(asset.download_urls.len(), 1, "冲突镜像地址必须被剔除");
                assert_eq!(asset.download_urls[0].source, UpdateSource::Github);
            }
            ManifestCheckOutcome::UpToDate { .. } => panic!("期望返回官方新版"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn race_ignores_broken_mirror_and_succeeds_with_healthy_one_and_reports_all_failed() {
        let manifest_json = serde_json::to_string(&sample_manifest("0.2.0", false)).unwrap();
        let app = Router::new()
            .route("/fail", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .route("/notfound", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/ok",
                get({
                    let body = manifest_json.clone();
                    move || async move {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        body
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let clients = UpdateHttpClients::build(true);
        let endpoints = vec![
            ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: format!("http://{addr}/fail"),
            },
            ManifestEndpoint {
                source: UpdateSource::Github,
                url: format!("http://{addr}/ok"),
            },
        ];
        let outcome = race_and_evaluate_manifests(
            &clients,
            &endpoints,
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(200),
            },
            &CancellationToken::new(),
        )
        .await
        .expect("单源故障时应成功使用健康源");
        assert!(matches!(
            outcome,
            ManifestCheckOutcome::Available(info) if info.version == "0.2.0" && info.source == UpdateSource::Github
        ));

        let only_404 = vec![ManifestEndpoint {
            source: UpdateSource::Github,
            url: format!("http://{addr}/notfound"),
        }];
        let err = race_and_evaluate_manifests(
            &clients,
            &only_404,
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(200),
            },
            &CancellationToken::new(),
        )
        .await
        .expect_err("全 404 应返回错误");
        assert!(
            matches!(err, RaceError::AllFailed(ref msg) if msg.contains("404")),
            "错误信息应包含状态码 404: {err:?}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn http_client_redirect_policy_blocks_untrusted_redirect_target() {
        let app = Router::new().route(
            "/redirect-evil",
            get(|| async { Redirect::temporary("https://evil.example/latest.json") }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = build_update_http_client_with_options(true, false, None);
        let err = client
            .get(format!("http://{addr}/redirect-evil"))
            .send()
            .await
            .expect_err("重定向到非受信任域名必须被拦截");
        assert!(err.is_redirect(), "应判定为重定向策略拦截错误，实际: {err}");
        let formatted = format_reqwest_error(&err);
        assert!(
            formatted.contains("不受信任"),
            "错误消息应明确指出重定向目标不受信任，实际: {formatted}"
        );
        server.abort();
    }

    /// 回归测试 [M-24]：超过 `MAX_MANIFEST_BYTES` (1 MiB) 的异常清单响应必须被有界读取拦截。
    #[tokio::test]
    async fn race_rejects_oversized_manifest_body() {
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

        let clients = UpdateHttpClients::build(true);
        let err = race_and_evaluate_manifests(
            &clients,
            &[ManifestEndpoint {
                source: UpdateSource::Github,
                url: format!("http://{addr}/huge"),
            }],
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(200),
            },
            &CancellationToken::new(),
        )
        .await
        .expect_err("超过 1 MiB 的清单响应必须被拒绝");
        assert!(
            matches!(err, RaceError::AllFailed(ref msg) if msg.contains("超过大小上限")),
            "预期体积超限错误，实际: {err:?}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn format_reqwest_error_preserves_connect_root_cause_chain() {
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let client = build_update_http_client_with_options(true, false, None);
        let err = client
            .get(format!("http://{dead_addr}/latest.json"))
            .send()
            .await
            .expect_err("已关闭本地端口应返回连接错误");
        assert!(
            should_retry_direct_without_proxy(&err),
            "本地端口拒绝连接应触发直连回退判定，实际: {err:?}"
        );
        let formatted = format_reqwest_error(&err);
        assert!(
            formatted.len() > err.to_string().len() + 5,
            "格式化错误应展开底层 source 链而不是仅停留在 error sending request: {formatted}"
        );
    }

    #[tokio::test]
    async fn dead_proxy_connect_error_falls_back_to_direct_client_and_succeeds() {
        let dead_proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_proxy_addr = dead_proxy_listener.local_addr().unwrap();
        drop(dead_proxy_listener);

        let manifest_json = serde_json::to_string(&sample_manifest("0.2.0", false)).unwrap();
        let app = Router::new().route(
            "/latest.json",
            get({
                let body = manifest_json.clone();
                move || async move { body }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        crate::ensure_rustls_ring_provider();
        let dead_proxy_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{dead_proxy_addr}")).unwrap())
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let direct_client = build_update_http_client_with_options(true, false, None);

        // 1. 仅用死代理客户端时应失败，且错误信息包含底层连接原因。
        let no_fallback_err = race_and_evaluate_manifests(
            &UpdateHttpClients::single(dead_proxy_client.clone()),
            &[ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: format!("http://{addr}/latest.json"),
            }],
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(200),
            },
            &CancellationToken::new(),
        )
        .await
        .expect_err("无回退时经由死代理请求必须失败");
        assert!(
            matches!(no_fallback_err, RaceError::AllFailed(ref msg) if msg.contains("Connect") || msg.contains("connect")),
            "错误信息应包含底层连接根因: {no_fallback_err:?}"
        );

        // 2. 携带直连回退客户端时，应自动绕过死代理并成功拉取清单。
        let clients = UpdateHttpClients {
            primary: dead_proxy_client,
            direct_fallback: Some(direct_client),
        };
        let outcome = race_and_evaluate_manifests(
            &clients,
            &[ManifestEndpoint {
                source: UpdateSource::Cnb,
                url: format!("http://{addr}/latest.json"),
            }],
            &RaceConfig {
                current_version: "0.1.3",
                install_kind: InstallKind::WindowsInstaller,
                arch_label: Some("x64"),
                allow_loopback_http: true,
                request_timeout: Duration::from_secs(5),
                grace_window: Duration::from_millis(200),
            },
            &CancellationToken::new(),
        )
        .await
        .expect("死代理失败时应自动回退直连成功");
        assert!(matches!(
            outcome,
            ManifestCheckOutcome::Available(info) if info.version == "0.2.0" && info.source == UpdateSource::Cnb
        ));

        server.abort();
    }
}
