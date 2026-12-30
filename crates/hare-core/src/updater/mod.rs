//! 版本更新检查、多源竞速择优与升级编排模块。

pub mod download;
pub mod manifest;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hare_plugin_api::services::shell::InstallerLaunchResult;
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub use self::manifest::{
    CNB_MANIFEST_URL, CNB_REPO_SLUG, GITHUB_MANIFEST_URL, ManifestCheckOutcome, ManifestEndpoint,
    UpdateSource, endpoints_for_channel,
};
pub use crate::core::update_channel::UpdateChannel;

use crate::state::app_state::AppState;

use self::download::{DownloadError, default_update_dir, download_verified_installer};
use self::manifest::{
    MANIFEST_REQUEST_TIMEOUT, RACE_GRACE_WINDOW, RaceConfig, RaceError, UpdateHttpClients,
    race_and_evaluate_manifests,
};

/// 当前程序的发行形态（编译期单一权威，不持久化）。
///
/// 供 `UpdateManager`、`manifest` 与设置「关于」页决定资产键名与自动安装能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// Windows Inno Setup 安装版，支持自动下载、静默安装与降权重启。
    WindowsInstaller,
    /// Windows 便携版（`portable` feature），仅引导打开下载页手动覆盖升级。
    WindowsPortable,
    /// Linux 标准版（`.tar.gz` 归档），引导打开下载页手动覆盖升级。
    LinuxStandard,
    /// Linux 便携版（`portable` feature），引导打开下载页手动覆盖升级。
    LinuxPortable,
}

impl InstallKind {
    /// 返回当前编译产物对应的发行形态。
    ///
    /// 返回：由 `cfg!(windows)` 与 `cfg!(feature = "portable")` 共同决定的唯一形态。
    pub fn current() -> Self {
        #[cfg(all(windows, not(feature = "portable")))]
        {
            Self::WindowsInstaller
        }
        #[cfg(all(windows, feature = "portable"))]
        {
            Self::WindowsPortable
        }
        #[cfg(all(not(windows), not(feature = "portable")))]
        {
            Self::LinuxStandard
        }
        #[cfg(all(not(windows), feature = "portable"))]
        {
            Self::LinuxPortable
        }
    }

    /// 是否支持应用内自动下载、安装与重启。
    pub fn supports_auto_install(self) -> bool {
        matches!(self, Self::WindowsInstaller)
    }

    /// 是否为便携版。
    pub fn is_portable(self) -> bool {
        matches!(self, Self::WindowsPortable | Self::LinuxPortable)
    }

    /// 构造静态 `latest.json` 清单中的资产键名。
    ///
    /// 参数：`arch` - 规范化架构标识（`x64` / `arm64`）。
    /// 返回：形如 `windows-x64-installer` 的资产键名。
    pub fn asset_key(self, arch: &str) -> String {
        match self {
            Self::WindowsInstaller => format!("windows-{arch}-installer"),
            Self::WindowsPortable => format!("windows-{arch}-portable"),
            Self::LinuxStandard => format!("linux-{arch}-standard"),
            Self::LinuxPortable => format!("linux-{arch}-portable"),
        }
    }
}

/// 解析当前编译目标的发布架构标识。
///
/// 返回：`x86_64` 返回 `Some("x64")`，`aarch64` 返回 `Some("arm64")`，其余架构返回 `None`。
pub fn current_arch_label() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("x64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// 单个经安全校验的镜像下载候选地址。
///
/// 隶属 `InstallerAsset`，按清单竞速实测耗时升序排列，供 `download_verified_installer`
/// 按序尝试并在远端故障时自动切换备用源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadMirror {
    /// 该下载地址所属分发源。
    pub source: UpdateSource,
    /// 经 HTTPS 与域名白名单校验的下载地址。
    pub url: String,
}

/// 经安全校验的 Windows 安装包资产元数据。
///
/// 隶属 `ReleaseInfo`，由 `updater::manifest` 评估并经跨源互验产出，
/// 供 `UpdateManager::download_and_install` 与 `download_verified_installer` 消费。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerAsset {
    /// 安装包精确文件名（如 `Hare-0.1.4-windows-x64-setup.exe`）。
    pub name: String,
    /// 按竞速优先级排序的候选下载地址列表（首项为主源，后续为同版本校验一致的备用源）。
    pub download_urls: Vec<DownloadMirror>,
    /// 预期文件字节数（严格大于 0）。
    pub size: u64,
    /// 预期小写 64 位 SHA-256 十六进制摘要。
    pub sha256: String,
}

/// 检测到的可用新版本信息。
///
/// 由 `updater::manifest` 产出并保存在 `UpdateState` 中，供设置「关于」页渲染更新说明与操作入口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// 规范化语义版本号（不含 `v` 前缀，如 `0.1.4`）。
    pub version: String,
    /// 发布标签名（如 `v0.1.4`）。
    pub tag_name: String,
    /// 本次竞速胜出的主分发源。
    pub source: UpdateSource,
    /// 发布页网页地址（经 HTTPS 与域名白名单校验，指向主分发源）。
    pub release_url: String,
    /// ISO-8601 发布时间（可选）。
    pub published_at: Option<String>,
    /// 裁剪后的更新说明摘要。
    pub notes: String,
    /// 仅在 `WindowsInstaller` 且匹配到合法安装包资产时为 `Some`。
    pub installer_asset: Option<InstallerAsset>,
}

/// 更新流程失败所处的阶段，用于关于页展示准确标题与重试动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFailureStage {
    /// 拉取或解析更新清单失败。
    Check,
    /// 下载或校验安装包失败。
    Download,
    /// 启动安装程序或交接失败。
    Install,
}

/// 版本更新状态机（由 `UpdateManager` 独占维护，单一权威）。
///
/// 由 `UpdateManager` 产生并经 `snapshot()` 供设置「关于」页与托盘状态消费。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateState {
    /// 尚未检查过、切换通道后重置，或启动静默失败后回退。
    #[default]
    Idle,
    /// 正在请求更新清单。
    Checking,
    /// 已确认当前版本为最新稳定版。
    UpToDate {
        /// 最近一次确认时间（Unix 毫秒时间戳）。
        checked_at_ms: u64,
        /// 本次确认已最新的响应源。
        source: UpdateSource,
    },
    /// 发现更高稳定版本。
    Available(ReleaseInfo),
    /// 正在流式下载 Windows 安装包。
    Downloading {
        /// 目标发布信息。
        release: ReleaseInfo,
        /// 当前实际传输中的分发源（发生故障转移时会同步切换为备用源）。
        active_source: UpdateSource,
        /// 已下载字节数。
        downloaded_bytes: u64,
        /// 总字节数（可选）。
        total_bytes: Option<u64>,
    },
    /// 安装包已就绪，正在等待系统 UAC 确认并交接给安装程序。
    Installing {
        /// 目标发布信息。
        release: ReleaseInfo,
    },
    /// 检查、下载或启动安装失败（下载/安装阶段保留 `release` 以便直接重试或手动下载）。
    Failed {
        /// 失败阶段。
        stage: UpdateFailureStage,
        /// 可读错误原因。
        message: String,
        /// 已知的新版本信息（检查阶段通常为 `None`）。
        release: Option<ReleaseInfo>,
    },
}

/// 检查更新的触发来源（决定失败与发现新版时的通知策略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTrigger {
    /// 应用启动后自动后台检查：发现新版发系统通知；失败静默回退 `Idle`。
    Startup,
    /// 用户主动触发：不发系统通知；失败进入 `Failed` 展示原因与重试。
    Manual,
}

/// 版本检查与安装升级状态机管理器（由 `AppState` 持有）。
///
/// 内部使用 `RwLock`/`Mutex` 维护异步更新状态与取消令牌，
/// 严格遵守 `state -> {last_applied_channel, check_cancel, download_cancel}` 锁序且绝不跨 `.await` 持锁。
pub struct UpdateManager {
    /// 当前运行版本（默认 `env!("CARGO_PKG_VERSION")`）。
    current_version: String,
    /// 当前发行形态（编译期派生）。
    install_kind: InstallKind,
    /// 当前发布架构标签（`x64` / `arm64` / `None`）。
    arch_label: Option<&'static str>,
    /// 测试环境静态覆盖端点；生产为 `None`（每次检查按 `AppState::update_channel()` 动态生成）。
    endpoints_override: Option<Vec<ManifestEndpoint>>,
    /// 单端点清单请求超时。
    request_timeout: Duration,
    /// 多源竞速短宽限窗口。
    grace_window: Duration,
    /// 安装包下载与握手临时目录。
    update_dir: PathBuf,
    /// 仅测试环境允许本地回环 `http://127.0.0.1` 清单与下载地址，生产恒为 `false`。
    allow_loopback_http: bool,
    /// 当前更新状态（短持锁读写，严禁跨 `.await` 持锁）。
    state: RwLock<UpdateState>,
    /// 单调递增的检查世代号，用于丢弃已被通道切换取消或过期的异步检查结果。
    check_generation: AtomicU64,
    /// 最近一次已应用或已检查的通道（仅用于在 `general-config` 变更时忽略与更新通道无关的修改）。
    last_applied_channel: Mutex<Option<UpdateChannel>>,
    /// 当前在途检查任务的取消令牌。
    check_cancel: Mutex<Option<CancellationToken>>,
    /// 当前在途下载任务的取消令牌。
    download_cancel: Mutex<Option<CancellationToken>>,
}

impl Default for UpdateManager {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateManager {
    /// 创建生产环境更新管理器（按配置动态竞速 CNB / GitHub 静态 `latest.json`）。
    pub fn new() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            install_kind: InstallKind::current(),
            arch_label: current_arch_label(),
            endpoints_override: None,
            request_timeout: MANIFEST_REQUEST_TIMEOUT,
            grace_window: RACE_GRACE_WINDOW,
            update_dir: default_update_dir(),
            allow_loopback_http: false,
            state: RwLock::new(UpdateState::Idle),
            check_generation: AtomicU64::new(0),
            last_applied_channel: Mutex::new(None),
            check_cancel: Mutex::new(None),
            download_cancel: Mutex::new(None),
        }
    }

    /// 以指定发行形态与初始状态构造更新管理器（供跨 crate UI 测试构造确定态）。
    ///
    /// 参数：`install_kind` - 模拟的发行形态；`initial_state` - 初始状态快照。
    /// 返回：带指定初始状态的 `UpdateManager`。
    pub fn with_initial_state(install_kind: InstallKind, initial_state: UpdateState) -> Self {
        Self {
            install_kind,
            state: RwLock::new(initial_state),
            ..Self::new()
        }
    }

    /// 测试专用构造函数：注入版本、发行形态、本地清单端点与临时目录。
    #[cfg(test)]
    pub(crate) fn new_for_test(
        current_version: &str,
        install_kind: InstallKind,
        arch_label: Option<&'static str>,
        endpoints: Vec<ManifestEndpoint>,
        update_dir: PathBuf,
    ) -> Self {
        Self {
            current_version: current_version.to_string(),
            install_kind,
            arch_label,
            endpoints_override: Some(endpoints),
            request_timeout: Duration::from_secs(5),
            grace_window: Duration::from_millis(120),
            update_dir,
            allow_loopback_http: true,
            state: RwLock::new(UpdateState::Idle),
            check_generation: AtomicU64::new(0),
            last_applied_channel: Mutex::new(None),
            check_cancel: Mutex::new(None),
            download_cancel: Mutex::new(None),
        }
    }

    /// 按当前系统代理状态实时构建本次更新请求使用的 HTTP 客户端对。
    ///
    /// 每次检查或下载按需构造，避免启动时冻结系统代理快照导致代理开关后行为异常，
    /// 同时提供死代理自动直连回退。
    /// 返回：带严格重定向白名单与 HTTPS 策略的 `UpdateHttpClients`。
    fn build_http_clients(&self) -> UpdateHttpClients {
        UpdateHttpClients::build(self.allow_loopback_http)
    }

    /// 读取当前更新状态快照。
    pub fn snapshot(&self) -> UpdateState {
        self.state.read().clone()
    }

    /// 返回当前发行形态。
    pub fn install_kind(&self) -> InstallKind {
        self.install_kind
    }

    /// 是否存在已检测到且尚未完成的新版本（供侧栏提示圆点与托盘状态判断）。
    pub fn has_available_update(&self) -> bool {
        matches!(
            *self.state.read(),
            UpdateState::Available(_)
                | UpdateState::Downloading { .. }
                | UpdateState::Installing { .. }
                | UpdateState::Failed {
                    release: Some(_),
                    ..
                }
        )
    }

    /// 当前是否处于下载或安装中（供设置页禁用通道切换控件）。
    pub fn is_transfer_or_install_active(&self) -> bool {
        matches!(
            *self.state.read(),
            UpdateState::Downloading { .. } | UpdateState::Installing { .. }
        )
    }

    /// 在内核完成配置加载后记录初始更新通道，避免后续修改无关通用设置项时误触发通道重置。
    ///
    /// 参数：`channel` - 启动时从 `ConfigManager` 读取的初始通道。
    /// 返回：无。
    pub fn sync_initial_channel(&self, channel: UpdateChannel) {
        let _state_guard = self.state.read();
        let mut last = self.last_applied_channel.lock();
        if last.is_none() {
            *last = Some(channel);
        }
    }

    /// 响应通用设置中的 `update_channel` 变更：仅当通道真实变化时取消在途检查并重置非活跃态。
    ///
    /// 若当前正在下载或安装则不打断在途任务，仅更新已记录通道供下次检查生效。
    /// 参数：`state` - 应用状态；`channel` - 变更后的最新通道。
    /// 返回：通道确实发生变化返回 `true`，与上次通道相同（无关通用配置变更）返回 `false`。
    pub fn on_channel_changed(&self, state: &Arc<AppState>, channel: UpdateChannel) -> bool {
        let should_notify = {
            let mut guard = self.state.write();
            let mut last = self.last_applied_channel.lock();
            if *last == Some(channel) {
                return false;
            }
            *last = Some(channel);
            drop(last);

            if matches!(
                *guard,
                UpdateState::Downloading { .. } | UpdateState::Installing { .. }
            ) {
                return true;
            }

            self.check_generation.fetch_add(1, Ordering::SeqCst);
            if let Some(token) = self.check_cancel.lock().take() {
                token.cancel();
            }
            let was_idle = matches!(*guard, UpdateState::Idle);
            *guard = UpdateState::Idle;
            !was_idle
        };

        let host = state.get_host();
        if should_notify {
            host.tray_set_update_available(None);
        }
        host.emit_update_state_changed();
        info!(channel = ?channel, "更新通道已切换，已重置旧通道检查状态");
        true
    }

    /// 发起一次异步版本更新检查（防重入：在 `Checking`/`Downloading`/`Installing` 态静默忽略）。
    ///
    /// 参数：`state` - 应用状态（用于读取当前通道、推送事件、更新托盘与按需发系统通知）；`trigger` - 启动检查或手动检查。
    /// 返回：无；实际竞速检查在进程级 tokio runtime 异步执行。
    pub fn check_for_updates(self: &Arc<Self>, state: &Arc<AppState>, trigger: CheckTrigger) {
        let channel = state.update_channel();
        let cancel = CancellationToken::new();
        let generation = {
            let mut guard = self.state.write();
            if trigger == CheckTrigger::Startup && !matches!(*guard, UpdateState::Idle) {
                return;
            }
            if matches!(
                *guard,
                UpdateState::Checking
                    | UpdateState::Downloading { .. }
                    | UpdateState::Installing { .. }
            ) {
                return;
            }
            *self.last_applied_channel.lock() = Some(channel);
            let generation = self.check_generation.fetch_add(1, Ordering::SeqCst) + 1;
            *self.check_cancel.lock() = Some(cancel.clone());
            *guard = UpdateState::Checking;
            generation
        };

        let host = state.get_host();
        host.emit_update_state_changed();

        let endpoints = self
            .endpoints_override
            .clone()
            .unwrap_or_else(|| endpoints_for_channel(channel));
        let manager = self.clone();
        let app_state = state.clone();

        crate::runtime::spawn(async move {
            let clients = manager.build_http_clients();
            let race_config = RaceConfig {
                current_version: &manager.current_version,
                install_kind: manager.install_kind,
                arch_label: manager.arch_label,
                allow_loopback_http: manager.allow_loopback_http,
                request_timeout: manager.request_timeout,
                grace_window: manager.grace_window,
            };
            let race_result =
                race_and_evaluate_manifests(&clients, &endpoints, &race_config, &cancel).await;

            let host = app_state.get_host();
            let post_action = {
                let mut guard = manager.state.write();
                if manager.check_generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                *manager.check_cancel.lock() = None;

                match race_result {
                    Ok(ManifestCheckOutcome::UpToDate { source }) => {
                        *guard = UpdateState::UpToDate {
                            checked_at_ms: unix_now_ms(),
                            source,
                        };
                        info!(
                            current = %manager.current_version,
                            source = source.display_name(),
                            "检查更新完成：当前已是最新版本"
                        );
                        CheckPostAction::ClearTray
                    }
                    Ok(ManifestCheckOutcome::Available(release)) => {
                        let release = *release;
                        let version = release.version.clone();
                        let source = release.source;
                        *guard = UpdateState::Available(release);
                        info!(
                            current = %manager.current_version,
                            latest = %version,
                            source = source.display_name(),
                            kind = ?manager.install_kind,
                            "检查更新发现新版本"
                        );
                        CheckPostAction::Available { version }
                    }
                    Err(RaceError::Cancelled) => {
                        return;
                    }
                    Err(RaceError::AllFailed(error)) => {
                        warn!(trigger = ?trigger, error = %error, "检查更新失败");
                        match trigger {
                            CheckTrigger::Startup => {
                                *guard = UpdateState::Idle;
                                CheckPostAction::EmitOnly
                            }
                            CheckTrigger::Manual => {
                                *guard = UpdateState::Failed {
                                    stage: UpdateFailureStage::Check,
                                    message: error,
                                    release: None,
                                };
                                CheckPostAction::ClearTray
                            }
                        }
                    }
                }
            };

            match post_action {
                CheckPostAction::ClearTray => {
                    host.tray_set_update_available(None);
                    host.emit_update_state_changed();
                }
                CheckPostAction::EmitOnly => {
                    host.emit_update_state_changed();
                }
                CheckPostAction::Available { version } => {
                    host.tray_set_update_available(Some(&version));
                    host.emit_update_state_changed();
                    if trigger == CheckTrigger::Startup {
                        let i18n = app_state.get_i18n_manager();
                        let lang = i18n.current_language();
                        let title = i18n
                            .t(&lang, "updater.notifyTitle")
                            .replace("{version}", &version);
                        let body = i18n
                            .t(&lang, "updater.notifyBody")
                            .replace("{version}", &version);
                        host.notify(&title, &body);
                    }
                }
            }
        });
    }

    /// 触发 Windows 安装版的自动下载（含备用源故障转移）、SHA-256 校验、安装程序启动与优雅退出流程。
    ///
    /// 仅当发行形态为 `WindowsInstaller`、当前状态持有有效 `InstallerAsset` 且不在途时生效。
    /// 参数：`state` - 应用状态。
    /// 返回：无；在进程级 tokio runtime 异步执行并通过 `Host` 推送进度。
    pub fn download_and_install(self: &Arc<Self>, state: &Arc<AppState>) {
        if !self.install_kind.supports_auto_install() {
            return;
        }
        let cancel = CancellationToken::new();
        let (release, asset) = {
            let mut guard = self.state.write();
            let candidate = match &*guard {
                UpdateState::Available(release) => Some(release.clone()),
                UpdateState::Failed {
                    release: Some(release),
                    ..
                } => Some(release.clone()),
                _ => None,
            };
            let Some(release) = candidate else {
                return;
            };
            let Some(asset) = release.installer_asset.clone() else {
                return;
            };
            let initial_source = asset
                .download_urls
                .first()
                .map(|m| m.source)
                .unwrap_or(release.source);
            // 在释放 state 写锁前安装取消令牌（严格遵守 state -> download_cancel 锁序），
            // 消除切换到 Downloading 态后 cancel_download 观测不到令牌的空窗。
            *self.download_cancel.lock() = Some(cancel.clone());
            *guard = UpdateState::Downloading {
                release: release.clone(),
                active_source: initial_source,
                downloaded_bytes: 0,
                total_bytes: Some(asset.size),
            };
            (release, asset)
        };

        state.get_host().emit_update_state_changed();

        let manager = self.clone();
        let app_state = state.clone();
        crate::runtime::spawn(async move {
            let host = app_state.get_host();
            let progress_manager = manager.clone();
            let progress_release = release.clone();
            let progress_host = host.clone();

            let clients = manager.build_http_clients();
            let download_result = download_verified_installer(
                &clients,
                &asset,
                &manager.update_dir,
                cancel,
                move |progress| {
                    *progress_manager.state.write() = UpdateState::Downloading {
                        release: progress_release.clone(),
                        active_source: progress.active_source,
                        downloaded_bytes: progress.downloaded_bytes,
                        total_bytes: progress.total_bytes,
                    };
                    progress_host.emit_update_state_changed();
                },
            )
            .await;

            // 下载结束即释放取消令牌句柄。
            *manager.download_cancel.lock() = None;

            let installer_path = match download_result {
                Ok(path) => path,
                Err(DownloadError::Cancelled) => {
                    info!(version = %release.version, "用户取消了更新包下载");
                    *manager.state.write() = UpdateState::Available(release);
                    host.emit_update_state_changed();
                    return;
                }
                Err(err) => {
                    warn!(version = %release.version, error = %err, "下载更新包失败");
                    *manager.state.write() = UpdateState::Failed {
                        stage: UpdateFailureStage::Download,
                        message: err.to_string(),
                        release: Some(release),
                    };
                    host.emit_update_state_changed();
                    return;
                }
            };

            *manager.state.write() = UpdateState::Installing {
                release: release.clone(),
            };
            host.emit_update_state_changed();

            let pid = std::process::id();
            let ready_signal_path = manager
                .update_dir
                .join(format!("ready-{pid}-{}.sig", uuid::Uuid::new_v4()));
            let args = vec![
                "/SILENT".to_string(),
                "/CLOSEAPPLICATIONS".to_string(),
                "/NORESTART".to_string(),
                "/RELAUNCH".to_string(),
                format!("/HARE_READY_FILE={}", ready_signal_path.display()),
                format!("/HARE_PID={pid}"),
            ];
            let installer_path_str = installer_path.to_string_lossy().into_owned();
            let host_api = app_state.get_host_api();
            match host_api
                .launch_installer(&installer_path_str, &args, &ready_signal_path)
                .await
            {
                Ok(InstallerLaunchResult::ReadyForHostExit) => {
                    info!(
                        version = %release.version,
                        installer = %installer_path_str,
                        "安装程序已通过权限确认并进入准备阶段，触发主程序优雅退出"
                    );
                    host.exit();
                }
                Ok(InstallerLaunchResult::Cancelled) => {
                    info!(version = %release.version, "用户取消了安装权限确认，恢复为有可用更新状态");
                    *manager.state.write() = UpdateState::Available(release);
                    host.emit_update_state_changed();
                }
                Err(err) => {
                    warn!(version = %release.version, error = %err, "启动更新安装程序失败");
                    *manager.state.write() = UpdateState::Failed {
                        stage: UpdateFailureStage::Install,
                        message: err.to_string(),
                        release: Some(release),
                    };
                    host.emit_update_state_changed();
                }
            }
        });
    }

    /// 取消当前正在进行的安装包下载任务（若无在途下载则静默忽略）。
    pub fn cancel_download(&self) {
        if let Some(token) = self.download_cancel.lock().as_ref() {
            token.cancel();
        }
    }
}

/// 检查结束释放锁后需执行的宿主副作用指令（仅限本文件内使用）。
enum CheckPostAction {
    /// 清空托盘新版本标记并广播状态变化。
    ClearTray,
    /// 仅广播状态变化（不改动托盘标记）。
    EmitOnly,
    /// 更新托盘新版本标记、广播状态变化并按触发来源决定是否发系统通知。
    Available {
        /// 发现的最新语义版本号。
        version: String,
    },
}

/// 统一处理「检查更新」应用级命令（托盘菜单与内置搜索命令共用）。
///
/// 先打开设置窗口并定位至「关于」页；若当前已有可用更新或在途下载/安装/检查，
/// 则直接保留原状态展示，不打断也不重复发起网络请求；其余态立即发起手动检查。
/// 参数：`state` - 应用状态。
/// 返回：无。
pub fn handle_check_for_updates_command(state: &Arc<AppState>) {
    state.get_host().show_settings_about();
    let updater = state.updater();
    let should_trigger = matches!(
        updater.snapshot(),
        UpdateState::Idle
            | UpdateState::UpToDate { .. }
            | UpdateState::Failed { release: None, .. }
    );
    if should_trigger {
        updater.check_for_updates(state, CheckTrigger::Manual);
    }
}

/// 读取当前 Unix 毫秒时间戳。
fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::host::Host;
    use crate::core::i18n::I18nManager;
    use crate::core::session_state::SessionStateEvent;
    use crate::sdk::HostApi;
    use crate::state::app_state::AppState;
    use axum::{Router, body::Body, http::StatusCode, routing::get};
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{
        StubModelService, StubParameterResolver, StubShellExecutor, StubStorageService,
        StubThemeProvider,
    };
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::shell::InstallerLaunchResult;
    use hare_plugin_api::services::storage::storage_service::StorageService;
    use hare_plugin_api::services::timer::TokioTimerManager;
    use hare_plugin_api::services::window::MonitorInfo;
    use hare_plugin_api::{CandidateId, PluginRuntimeState};
    use parking_lot::Mutex;
    use sha2::{Digest as _, Sha256};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct UpdaterTestHost {
        notifications: Mutex<Vec<(String, String)>>,
        tray_updates: Mutex<Vec<Option<String>>>,
        state_events: AtomicUsize,
        about_opens: AtomicUsize,
        exits: AtomicUsize,
    }

    impl Host for UpdaterTestHost {
        fn hide_main_window(&self) {}
        fn show_main_window(&self) {}
        fn is_main_window_visible(&self) -> bool {
            false
        }
        fn set_main_window_position(&self, _x: i32, _y: i32) {}
        fn main_window_position(&self) -> Option<(i32, i32)> {
            None
        }
        fn monitor_info(&self) -> Vec<MonitorInfo> {
            Vec::new()
        }
        fn show_settings_window(&self) {}
        fn show_settings_about(&self) {
            self.about_opens.fetch_add(1, Ordering::SeqCst);
        }
        fn hide_settings_window(&self) {}
        fn set_settings_window_title(&self, _title: &str) {}
        fn notify(&self, title: &str, body: &str) {
            self.notifications
                .lock()
                .push((title.to_string(), body.to_string()));
        }
        fn exit(&self) {
            self.exits.fetch_add(1, Ordering::SeqCst);
        }
        fn emit_session_state(&self, _event: SessionStateEvent) {}
        fn emit_candidates_ready(&self) {}
        fn emit_config_changed(&self, _c: &str, _t: &str) {}
        fn emit_inspector_state_updated(&self) {}
        fn emit_icon_updated(&self, _g: u64, _id: CandidateId, _icon: &str) {}
        fn emit_plugin_installed(&self, _p: &str, _n: &str, _v: &str) {}
        fn emit_plugin_uninstalled(&self, _p: &str) {}
        fn emit_plugin_state_changed(&self, _p: &str, _s: PluginRuntimeState, _e: bool) {}
        fn emit_update_state_changed(&self) {
            self.state_events.fetch_add(1, Ordering::SeqCst);
        }
        fn tray_set_visible(&self, _v: bool) {}
        fn tray_update_language(&self) {}
        fn tray_set_game_mode(&self, _c: bool) {}
        fn tray_set_update_available(&self, version: Option<&str>) {
            self.tray_updates.lock().push(version.map(str::to_string));
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn single_endpoint(url: String) -> Vec<ManifestEndpoint> {
        vec![ManifestEndpoint {
            source: UpdateSource::Github,
            url,
        }]
    }

    fn build_test_state(
        updater: Arc<UpdateManager>,
        shell: Arc<StubShellExecutor>,
    ) -> (Arc<AppState>, Arc<UpdaterTestHost>) {
        let mut platform = mock_platform_services();
        platform.shell_executor = shell;
        platform.theme_provider = Arc::new(StubThemeProvider);
        let storage: Arc<dyn StorageService> = Arc::new(StubStorageService);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(storage)
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build mock HostApi"),
        );
        let host = Arc::new(UpdaterTestHost::default());
        let state = Arc::new(AppState::new());
        state.set_host(host.clone());
        state.set_host_api(host_api);
        let locales_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let i18n = I18nManager::load(locales_dir);
        i18n.set_language("zh-Hans");
        state.set_i18n_manager(i18n);
        state.set_updater(updater);
        (state, host)
    }

    async fn wait_until<F>(mut predicate: F)
    where
        F: FnMut() -> bool,
    {
        for _ in 0..100 {
            if predicate() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("等待状态转换超时");
    }

    fn make_manifest_json(version: &str, download_url: String, payload: &[u8]) -> String {
        let mut assets = HashMap::new();
        assets.insert(
            "windows-x64-installer".to_string(),
            manifest::ManifestAsset {
                name: format!("Hare-{version}-windows-x64-setup.exe"),
                url: download_url,
                size: payload.len() as u64,
                sha256: sha256_hex(payload),
            },
        );
        let m = manifest::UpdateManifest {
            schema_version: 1,
            version: version.to_string(),
            tag_name: format!("v{version}"),
            prerelease: false,
            published_at: Some("2026-12-23T08:00:00Z".to_string()),
            release_url: format!("https://github.com/1gcat/Hare/releases/tag/v{version}"),
            notes: "## 更新记录\n- 修复问题".to_string(),
            assets,
        };
        serde_json::to_string(&m).unwrap()
    }

    #[tokio::test]
    async fn startup_check_finds_update_notifies_once_and_updates_tray() {
        let payload = b"setup-bytes".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let body = manifest_body.clone();
                async move { body }
            }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        updater.check_for_updates(&state, CheckTrigger::Startup);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;

        assert_eq!(host.notifications.lock().len(), 1);
        assert_eq!(
            host.tray_updates.lock().as_slice(),
            &[Some("0.2.0".to_string())]
        );
        assert!(host.state_events.load(Ordering::SeqCst) >= 1);
        server.abort();
    }

    #[tokio::test]
    async fn startup_check_error_resets_silently_to_idle_without_notification() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/latest.json",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        updater.check_for_updates(&state, CheckTrigger::Startup);
        wait_until(|| {
            matches!(updater.snapshot(), UpdateState::Idle)
                && host.state_events.load(Ordering::SeqCst) >= 2
        })
        .await;
        assert!(host.notifications.lock().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn manual_check_error_enters_failed_and_does_not_notify() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/latest.json", get(|| async { StatusCode::NOT_FOUND }));
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| {
            matches!(
                updater.snapshot(),
                UpdateState::Failed {
                    stage: UpdateFailureStage::Check,
                    release: None,
                    ..
                }
            )
        })
        .await;
        assert!(host.notifications.lock().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn channel_change_cancels_in_flight_check_and_ignores_unchanged_channel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = b"setup-slow".to_vec();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let body = manifest_body.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    body
                }
            }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, _) = build_test_state(updater.clone(), shell);

        updater.sync_initial_channel(UpdateChannel::Auto);
        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Checking)).await;

        // 相同通道重复触发应忽略，不打断在途检查。
        assert!(!updater.on_channel_changed(&state, UpdateChannel::Auto));
        assert!(matches!(updater.snapshot(), UpdateState::Checking));

        // 切换到真实不同的通道应立刻取消在途检查并回到 Idle，且过期响应不会回写。
        assert!(updater.on_channel_changed(&state, UpdateChannel::Cnb));
        assert!(matches!(updater.snapshot(), UpdateState::Idle));

        tokio::time::sleep(Duration::from_millis(320)).await;
        assert!(
            matches!(updater.snapshot(), UpdateState::Idle),
            "已取消的旧通道检查结果绝不能回写覆盖状态机"
        );
        server.abort();
    }

    #[tokio::test]
    async fn download_and_install_uac_cancelled_returns_to_available_without_exit() {
        let payload = b"installer-payload-uac-cancel".to_vec();
        let payload_clone = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new()
            .route(
                "/latest.json",
                get(move || {
                    let body = manifest_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/setup.exe",
                get(move || {
                    let data = payload_clone.clone();
                    async move { data }
                }),
            );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        shell.set_installer_launch_outcome(Ok(InstallerLaunchResult::Cancelled));
        let (state, host) = build_test_state(updater.clone(), shell.clone());

        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;

        updater.download_and_install(&state);
        wait_until(|| {
            !shell.installer_launches.lock().is_empty()
                && matches!(updater.snapshot(), UpdateState::Available(_))
        })
        .await;
        assert_eq!(host.exits.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn download_and_install_ready_triggers_graceful_host_exit_with_expected_args() {
        let payload = b"installer-payload-ready".to_vec();
        let payload_clone = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new()
            .route(
                "/latest.json",
                get(move || {
                    let body = manifest_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/setup.exe",
                get(move || {
                    let data = payload_clone.clone();
                    async move { data }
                }),
            );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        shell.set_installer_launch_outcome(Ok(InstallerLaunchResult::ReadyForHostExit));
        let (state, host) = build_test_state(updater.clone(), shell.clone());

        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;

        updater.download_and_install(&state);
        wait_until(|| host.exits.load(Ordering::SeqCst) == 1).await;

        let launches = shell.installer_launches.lock();
        assert_eq!(launches.len(), 1);
        let (exe_path, args, _sig) = &launches[0];
        assert!(exe_path.ends_with("Hare-0.2.0-windows-x64-setup.exe"));
        assert!(args.iter().any(|a| a == "/SILENT"));
        assert!(args.iter().any(|a| a == "/CLOSEAPPLICATIONS"));
        assert!(args.iter().any(|a| a == "/NORESTART"));
        assert!(args.iter().any(|a| a == "/RELAUNCH"));
        assert!(args.iter().any(|a| a.starts_with("/HARE_READY_FILE=")));
        assert!(args.iter().any(|a| a.starts_with("/HARE_PID=")));
        server.abort();
    }

    #[tokio::test]
    async fn reentrant_check_and_download_ignored_while_in_flight() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = b"slow".to_vec();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let hits = hits_clone.clone();
                let body = manifest_body.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(180)).await;
                    body
                }
            }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, _) = build_test_state(updater.clone(), shell);

        updater.check_for_updates(&state, CheckTrigger::Manual);
        updater.check_for_updates(&state, CheckTrigger::Manual);
        updater.download_and_install(&state);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "检查在途期间应忽略重复检查请求"
        );
        server.abort();
    }

    #[tokio::test]
    async fn cancel_download_restores_available_state() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let total = 20 * 1024;
        let payload_dummy = vec![b'a'; total];
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload_dummy);
        let app = Router::new()
            .route(
                "/latest.json",
                get(move || {
                    let body = manifest_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/setup.exe",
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
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, _) = build_test_state(updater.clone(), shell);

        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;

        updater.download_and_install(&state);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Downloading { .. })).await;
        updater.cancel_download();
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;
        server.abort();
    }

    #[tokio::test]
    async fn check_for_updates_command_preserves_available_state_and_opens_about() {
        let payload = b"setup-bytes".to_vec();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let hits = hits_clone.clone();
                let body = manifest_body.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    body
                }
            }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        updater.check_for_updates(&state, CheckTrigger::Startup);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 模拟托盘/命令触发 CheckForUpdates：已有 Available 时只开关于页，不重查冲回 Checking。
        handle_check_for_updates_command(&state);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(host.about_opens.load(Ordering::SeqCst), 1);
        assert!(matches!(updater.snapshot(), UpdateState::Available(_)));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn check_for_updates_command_preserves_download_failure_with_release() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let hits = hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let failed_release = ReleaseInfo {
            version: "0.2.0".to_string(),
            tag_name: "v0.2.0".to_string(),
            source: UpdateSource::Github,
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.0".to_string(),
            published_at: None,
            notes: String::new(),
            installer_asset: None,
        };
        *updater.state.write() = UpdateState::Failed {
            stage: UpdateFailureStage::Download,
            message: "download failed".to_string(),
            release: Some(failed_release.clone()),
        };
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        handle_check_for_updates_command(&state);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(host.about_opens.load(Ordering::SeqCst), 1);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "已有已知版本的下载失败态不应被重查覆盖"
        );
        assert!(matches!(
            updater.snapshot(),
            UpdateState::Failed {
                stage: UpdateFailureStage::Download,
                release: Some(r),
                ..
            } if r.version == failed_release.version
        ));
        server.abort();
    }

    #[tokio::test]
    async fn manual_recheck_failure_clears_stale_tray_update_label() {
        let should_fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let should_fail_clone = should_fail.clone();
        let payload = b"setup-bytes".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let fail = should_fail_clone.clone();
                let body = manifest_body.clone();
                async move {
                    if fail.load(Ordering::SeqCst) {
                        (StatusCode::INTERNAL_SERVER_ERROR, String::new())
                    } else {
                        (StatusCode::OK, body)
                    }
                }
            }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;
        assert_eq!(
            host.tray_updates.lock().last(),
            Some(&Some("0.2.0".to_string()))
        );

        should_fail.store(true, Ordering::SeqCst);
        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| {
            matches!(
                updater.snapshot(),
                UpdateState::Failed {
                    stage: UpdateFailureStage::Check,
                    release: None,
                    ..
                }
            )
        })
        .await;
        assert_eq!(
            host.tray_updates.lock().last(),
            Some(&None),
            "手动重查失败清空版本态时必须同步清除托盘旧版本标识"
        );
        server.abort();
    }

    #[tokio::test]
    async fn startup_check_skips_when_already_checked_manually() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let payload = b"setup-bytes".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_body =
            make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let hits = hits_clone.clone();
                let body = manifest_body.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    body
                }
            }),
        );
        let server = crate::runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        // 先手动检查发现新版（不弹系统通知）
        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(host.notifications.lock().is_empty());

        // 随后延迟触发的启动检查应直接跳过，不重复请求也不重弹通知
        updater.check_for_updates(&state, CheckTrigger::Startup);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(host.notifications.lock().is_empty());
        server.abort();
    }

    #[test]
    fn ring_provider_install_is_idempotent_and_builds_https_client() {
        crate::ensure_rustls_ring_provider();
        crate::ensure_rustls_ring_provider();
        let _clients = UpdateHttpClients::build(false);
    }

    #[tokio::test]
    async fn production_update_manager_client_rejects_http_urls() {
        let updater = UpdateManager::new();
        let clients = updater.build_http_clients();
        for client in std::iter::once(&clients.primary).chain(clients.direct_fallback.as_ref()) {
            let err = client
                .get("http://127.0.0.1:1/latest.json")
                .send()
                .await
                .expect_err("生产 HTTP 客户端必须开启 https_only 拒绝明文 HTTP 请求与降级重定向");
            let msg = err.to_string().to_lowercase();
            assert!(
                msg.contains("https") || err.is_builder(),
                "应因非 HTTPS 策略直接拒绝，而非尝试发起明文 TCP 连接: {err}"
            );
        }
        assert!(
            clients.direct_fallback.is_some(),
            "生产更新器必须配置直连回退客户端以应对残留失效的系统代理"
        );
    }

    #[test]
    fn updater_i18n_keys_exist_in_all_three_locales() {
        let locales_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let i18n = I18nManager::load(locales_dir);
        let keys = [
            "components.general-config.fields.check_update_on_startup.label",
            "components.general-config.fields.check_update_on_startup.note",
            "components.general-config.fields.update_channel.label",
            "components.general-config.fields.update_channel.note",
            "components.general-config.options.update_channel.auto",
            "components.general-config.options.update_channel.cnb",
            "components.general-config.options.update_channel.github",
            "tray.checkUpdate",
            "tray.updateAvailable",
            "updater.notifyTitle",
            "updater.notifyBody",
            "updater.searchBadgeLabel",
            "updater.searchBadgeDownloading",
            "updater.searchBadgeInstalling",
            "updater.searchBadgeFailed",
            "updater.searchBadgeTooltip",
            "updater.searchBadgeDownloadingTooltip",
            "updater.searchBadgeInstallingTooltip",
            "updater.searchBadgeFailedTooltip",
            "updater.searchBadgeDismissTooltip",
            "settings.aboutPage.editionInstaller",
            "settings.aboutPage.editionPortable",
            "settings.aboutPage.editionStandard",
            "settings.aboutPage.updateTitle",
            "settings.aboutPage.updateIdleHint",
            "settings.aboutPage.updateChecking",
            "settings.aboutPage.updateUpToDate",
            "settings.aboutPage.updateCheck",
            "settings.aboutPage.updateRecheck",
            "settings.aboutPage.updateInstallerHint",
            "settings.aboutPage.updatePortableHint",
            "settings.aboutPage.updateLinuxHint",
            "settings.aboutPage.updateInstallerAssetMissingHint",
            "settings.aboutPage.updateDownloadAndInstall",
            "settings.aboutPage.updateOpenDownload",
            "settings.aboutPage.updateViewReleaseNotes",
            "settings.aboutPage.updateDownloadingTitle",
            "settings.aboutPage.updateDownloadedOnly",
            "settings.aboutPage.updateInstallingTitle",
            "settings.aboutPage.updateInstallingHint",
            "settings.aboutPage.updateInstallingButton",
            "settings.aboutPage.updateCheckFailedTitle",
            "settings.aboutPage.updateDownloadFailedTitle",
            "settings.aboutPage.updateInstallFailedTitle",
            "settings.aboutPage.updateManualDownload",
            "settings.aboutPage.updateRetry",
            "settings.aboutPage.updateChannelTitle",
            "settings.aboutPage.updateChannelHint",
            "settings.aboutPage.updateChannelAuto",
            "settings.aboutPage.updateChannelCnb",
            "settings.aboutPage.updateChannelGithub",
            "settings.aboutPage.updateSourceGithub",
            "settings.aboutPage.updateSourceCnb",
            "settings.aboutPage.updateSourceTag",
        ];
        for lang in ["zh-Hans", "zh-Hant", "en"] {
            for key in keys {
                let translated = i18n.t(lang, key);
                assert!(
                    !translated.trim().is_empty() && translated != key,
                    "语言 {lang} 缺失更新文案 key: {key}"
                );
            }
        }
    }
}
