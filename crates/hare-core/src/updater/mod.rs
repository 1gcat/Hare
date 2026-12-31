//! 版本更新检查、多源竞速择优与升级编排模块。

pub mod download;
pub mod manifest;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hare_plugin_api::services::shell::InstallerLaunchResult;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub use self::manifest::{
    CNB_MANIFEST_URL, CNB_REPO_SLUG, GITHUB_MANIFEST_URL, ManifestCheckOutcome, ManifestEndpoint,
    UpdateSource, endpoints_for_channel,
};
pub use crate::core::update_channel::UpdateChannel;

use crate::state::app_state::AppState;

use self::download::{
    DownloadError, cleanup_stale_update_files, default_update_dir, download_verified_installer,
};
use self::manifest::{
    MANIFEST_REQUEST_TIMEOUT, RACE_GRACE_WINDOW, RaceConfig, RaceError, UpdateHttpClients,
    is_allowed_url, race_and_evaluate_manifests,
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
    /// 刚通过自动安装升级并重启完成（由新进程校验待核验标记确认，用户确认或自动收敛后回到 `Idle`）。
    JustUpdated {
        /// 升级前的旧版本号（不含 `v` 前缀）。
        from_version: String,
        /// 当前已生效的新版本号（不含 `v` 前缀）。
        version: String,
        /// 目标版本的受信任发布页链接（可选）。
        release_url: Option<String>,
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

/// 安装交接前写入的待核验更新标记文件名（位于 `update_dir` 下，重启后一次性消费并删除）。
const PENDING_UPDATE_MARKER_FILE: &str = "pending-update.json";

/// 待核验更新标记的最大有效时长（24 小时），超期视为陈旧记录直接丢弃。
const PENDING_UPDATE_MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;

/// 安装程序通过权限确认前落盘的一次性升级标记（仅限本文件内使用），由重启后的进程核验真实升级结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PendingUpdateMarker {
    /// 发起升级前的旧版本号（不含 `v` 前缀）。
    #[serde(default)]
    from_version: String,
    /// 预期升级至的目标版本号（不含 `v` 前缀）。
    #[serde(default)]
    target_version: String,
    /// 目标版本的发布页链接（消费时须经 `is_allowed_url` 信任域名校验）。
    #[serde(default)]
    release_url: String,
    /// 命中的分发源标识（`"cnb"` 或 `"github"`）。
    #[serde(default)]
    source: String,
    /// 交接落盘时刻的 Unix 毫秒时间戳。
    #[serde(default)]
    initiated_at_ms: u64,
}

/// 应用启动后首次自动检查更新的延迟时长（避开冷启动网络/代理未就绪与候选预热）。
pub const STARTUP_AUTO_CHECK_DELAY: Duration = Duration::from_secs(20);

/// 两次成功自动检查之间的墙钟冷却周期（12 小时）。
pub const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

/// 自动检查连续失败时的短退避阶梯（5 分钟 → 30 分钟 → 2 小时，第 4 次起回落至 12 小时）。
const AUTO_CHECK_FAILURE_BACKOFFS: [Duration; 3] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(2 * 60 * 60),
];

/// 检查更新的触发来源（决定状态切换与失败处理策略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTrigger {
    /// 后台自动检查（启动宽延迟 / 搜索窗唤起节流 / 重开开关）：静默执行不切 `Checking`、不发系统弹窗、失败保留原态并退避。
    Auto,
    /// 用户主动触发：立即切入 `Checking`、不发系统弹窗、失败进入 `Failed` 展示原因与重试。
    Manual,
}

/// 自动更新检查的墙钟节流与失败退避追踪状态（仅限本文件内使用，锁序严格位于 `state` 之后或独立获取）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AutoCheckSchedule {
    /// 最近一次成功完成清单检查（`UpToDate` 或 `Available`）的 Unix 毫秒时间戳。
    last_success_ms: Option<u64>,
    /// 最近一次自动检查失败的 Unix 毫秒时间戳。
    last_failure_ms: Option<u64>,
    /// 连续自动检查失败次数（任一检查成功后清零）。
    consecutive_failures: u32,
}

/// 计算指定连续失败次数对应的退避等待时长（1→5m、2→30m、3→2h、4+→12h）。
///
/// 参数：`consecutive_failures` - 连续自动检查失败次数。
/// 返回：下次允许自动重试前需等待的墙钟时长。
fn auto_check_failure_backoff(consecutive_failures: u32) -> Duration {
    match consecutive_failures {
        1 => AUTO_CHECK_FAILURE_BACKOFFS[0],
        2 => AUTO_CHECK_FAILURE_BACKOFFS[1],
        3 => AUTO_CHECK_FAILURE_BACKOFFS[2],
        _ => AUTO_CHECK_INTERVAL,
    }
}

/// 按当前墙钟时间戳与历史记录判定此时是否允许发起后台自动检查。
///
/// 系统时钟回拨（`now_ms < recorded_ms`）时视作历史时间戳失效并允许检查，避免永久锁死；
/// 休眠跨时后墙钟差值自然覆盖冷却窗口。
/// 参数：`now_ms` - 当前 Unix 毫秒时间戳；`schedule` - 历史检查节流记录。
/// 返回：满足冷却或退避条件返回 `true`，否则返回 `false`。
fn should_run_auto_check(now_ms: u64, schedule: &AutoCheckSchedule) -> bool {
    if let Some(fail_ms) = schedule.last_failure_ms
        && schedule
            .last_success_ms
            .is_none_or(|ok_ms| fail_ms >= ok_ms)
    {
        if now_ms < fail_ms {
            return true;
        }
        let wait_ms = auto_check_failure_backoff(schedule.consecutive_failures).as_millis() as u64;
        return now_ms.saturating_sub(fail_ms) >= wait_ms;
    }
    if let Some(ok_ms) = schedule.last_success_ms {
        if now_ms < ok_ms {
            return true;
        }
        let interval_ms = AUTO_CHECK_INTERVAL.as_millis() as u64;
        return now_ms.saturating_sub(ok_ms) >= interval_ms;
    }
    true
}

/// 版本检查与安装升级状态机管理器（由 `AppState` 持有）。
///
/// 内部使用 `RwLock`/`Mutex` 维护异步更新状态、节流调度与取消令牌，
/// 严格遵守 `state -> {last_applied_channel, check_cancel, download_cancel, schedule}` 锁序且绝不跨 `.await` 持锁。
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
    /// 当前在途检查任务的取消令牌（同时作为 `Auto` 与 `Manual` 共用的在途防重入标记）。
    check_cancel: Mutex<Option<CancellationToken>>,
    /// 当前在途下载任务的取消令牌。
    download_cancel: Mutex<Option<CancellationToken>>,
    /// 后台自动检查的墙钟冷却与失败退避状态。
    schedule: Mutex<AutoCheckSchedule>,
    /// 最近一次已知的「自动检查更新」开关值（仅用于在 `general-config` 变更时精准识别 `false -> true` 边沿）。
    last_auto_check_enabled: AtomicBool,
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
            schedule: Mutex::new(AutoCheckSchedule::default()),
            last_auto_check_enabled: AtomicBool::new(true),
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

    /// 以指定发行形态、初始状态与隔离临时目录构造更新管理器（供会触发下载/检查/标记读写的 UI 测试避免触碰本机临时目录或外网）。
    ///
    /// 参数：`install_kind` - 模拟的发行形态；`initial_state` - 初始状态快照；`update_dir` - 测试隔离目录。
    /// 返回：带指定初始状态、隔离目录与离线空端点的 `UpdateManager`。
    pub fn with_initial_state_in_dir(
        install_kind: InstallKind,
        initial_state: UpdateState,
        update_dir: PathBuf,
    ) -> Self {
        Self {
            install_kind,
            update_dir,
            endpoints_override: Some(Vec::new()),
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
            schedule: Mutex::new(AutoCheckSchedule::default()),
            last_auto_check_enabled: AtomicBool::new(true),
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
                *self.schedule.lock() = AutoCheckSchedule::default();
                return true;
            }

            self.check_generation.fetch_add(1, Ordering::SeqCst);
            if let Some(token) = self.check_cancel.lock().take() {
                token.cancel();
            }
            *self.schedule.lock() = AutoCheckSchedule::default();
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

    /// 在内核完成配置加载后记录初始「自动检查更新」开关值，避免修改无关通用项提前触发检查。
    ///
    /// 参数：`enabled` - 启动时从 `ConfigManager` 读取的开关值。
    /// 返回：无。
    pub fn sync_initial_auto_check_enabled(&self, enabled: bool) {
        self.last_auto_check_enabled
            .store(enabled, Ordering::SeqCst);
    }

    /// 响应通用设置中的 `auto_check_updates` 变更：仅在由关闭切换为开启（`false -> true`）时按节流条件触发后台检查。
    ///
    /// 参数：`state` - 应用状态；`enabled` - 变更后的最新开关值。
    /// 返回：若发生 `false -> true` 切换并成功拉起自动检查返回 `true`，否则返回 `false`。
    pub fn on_auto_check_setting_changed(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        enabled: bool,
    ) -> bool {
        let prev = self.last_auto_check_enabled.swap(enabled, Ordering::SeqCst);
        if !prev && enabled {
            self.maybe_auto_check(state)
        } else {
            false
        }
    }

    /// 在满足自动检查开关、非游戏模式与墙钟冷却/退避条件时，非阻塞发起一次静默后台检查。
    ///
    /// 参数：`state` - 应用状态。
    /// 返回：本次实际拉起后台检查返回 `true`，被开关、游戏模式、在途任务或冷却期跳过返回 `false`。
    pub fn maybe_auto_check(self: &Arc<Self>, state: &Arc<AppState>) -> bool {
        self.maybe_auto_check_at(state, unix_now_ms())
    }

    /// 指定墙钟时间戳评估并按需发起后台自动检查（供单元测试确定性验证冷却、休眠与时钟回拨）。
    ///
    /// 参数：`state` - 应用状态；`now_ms` - 当前 Unix 毫秒时间戳。
    /// 返回：本次实际拉起后台检查返回 `true`，否则返回 `false`。
    pub(crate) fn maybe_auto_check_at(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        now_ms: u64,
    ) -> bool {
        if !state.is_auto_check_updates() || state.get_game_mode() {
            return false;
        }
        self.start_check(state, CheckTrigger::Auto, Some(now_ms))
    }

    /// 发起一次异步版本更新检查。
    ///
    /// - `CheckTrigger::Auto`：在途静默执行、不切入 `Checking` 避免闪烁，失败保留原状态并记录退避；
    /// - `CheckTrigger::Manual`：若存在在途 `Auto` 检查则取消并接管，立即切入 `Checking` 展示进度。
    ///
    /// 参数：`state` - 应用状态；`trigger` - 自动检查或手动检查。
    /// 返回：无；实际竞速检查在进程级 tokio runtime 异步执行。
    pub fn check_for_updates(self: &Arc<Self>, state: &Arc<AppState>, trigger: CheckTrigger) {
        let _ = self.start_check(state, trigger, None);
    }

    /// 统一的检查入口：在单次持锁内完成状态门禁、墙钟节流判定与取消令牌安装（各同级互斥锁彼此不嵌套）。
    ///
    /// 参数：`state` - 应用状态；`trigger` - 触发来源；`auto_check_now_ms` - 为 `Some` 时对 `Auto` 执行墙钟节流门禁。
    /// 返回：实际启动异步竞速任务返回 `true`，被门禁跳过返回 `false`。
    fn start_check(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        trigger: CheckTrigger,
        auto_check_now_ms: Option<u64>,
    ) -> bool {
        let channel = state.update_channel();
        let cancel = CancellationToken::new();
        let (generation, emit_on_start) = {
            let mut guard = self.state.write();
            match trigger {
                CheckTrigger::Auto => {
                    if matches!(
                        *guard,
                        UpdateState::Checking
                            | UpdateState::Downloading { .. }
                            | UpdateState::Installing { .. }
                            | UpdateState::Failed {
                                stage: UpdateFailureStage::Download | UpdateFailureStage::Install,
                                ..
                            }
                    ) {
                        return false;
                    }
                    if self.check_cancel.lock().is_some() {
                        return false;
                    }
                    if let Some(now_ms) = auto_check_now_ms
                        && !should_run_auto_check(now_ms, &self.schedule.lock())
                    {
                        return false;
                    }
                    *self.last_applied_channel.lock() = Some(channel);
                    let generation = self.check_generation.fetch_add(1, Ordering::SeqCst) + 1;
                    *self.check_cancel.lock() = Some(cancel.clone());
                    (generation, false)
                }
                CheckTrigger::Manual => {
                    if matches!(
                        *guard,
                        UpdateState::Checking
                            | UpdateState::Downloading { .. }
                            | UpdateState::Installing { .. }
                    ) {
                        return false;
                    }
                    // 若后台 Auto 检查正在进行，取消其令牌并由 Manual 立即接管。
                    if let Some(prev) = self.check_cancel.lock().take() {
                        prev.cancel();
                    }
                    *self.last_applied_channel.lock() = Some(channel);
                    let generation = self.check_generation.fetch_add(1, Ordering::SeqCst) + 1;
                    *self.check_cancel.lock() = Some(cancel.clone());
                    *guard = UpdateState::Checking;
                    (generation, true)
                }
            }
        };

        if emit_on_start {
            state.get_host().emit_update_state_changed();
        }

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
                if manager.check_generation.load(Ordering::SeqCst) != generation
                    || matches!(
                        *guard,
                        UpdateState::Downloading { .. } | UpdateState::Installing { .. }
                    )
                {
                    return;
                }
                *manager.check_cancel.lock() = None;
                let finished_ms = unix_now_ms();

                match race_result {
                    Ok(ManifestCheckOutcome::UpToDate { source }) => {
                        {
                            let mut sched = manager.schedule.lock();
                            sched.last_success_ms = Some(finished_ms);
                            sched.last_failure_ms = None;
                            sched.consecutive_failures = 0;
                        }
                        if trigger == CheckTrigger::Auto
                            && matches!(*guard, UpdateState::JustUpdated { .. })
                        {
                            info!(
                                current = %manager.current_version,
                                source = source.display_name(),
                                "后台自动检查确认已是最新版本，保留尚未确认的升级成功提示"
                            );
                            CheckPostAction::None
                        } else {
                            *guard = UpdateState::UpToDate {
                                checked_at_ms: finished_ms,
                                source,
                            };
                            info!(
                                current = %manager.current_version,
                                source = source.display_name(),
                                "检查更新完成：当前已是最新版本"
                            );
                            CheckPostAction::ClearTray
                        }
                    }
                    Ok(ManifestCheckOutcome::Available(release)) => {
                        {
                            let mut sched = manager.schedule.lock();
                            sched.last_success_ms = Some(finished_ms);
                            sched.last_failure_ms = None;
                            sched.consecutive_failures = 0;
                        }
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
                            CheckTrigger::Auto => {
                                let mut sched = manager.schedule.lock();
                                sched.last_failure_ms = Some(finished_ms);
                                sched.consecutive_failures =
                                    sched.consecutive_failures.saturating_add(1);
                                CheckPostAction::None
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
                CheckPostAction::None => {}
                CheckPostAction::ClearTray => {
                    host.tray_set_update_available(None);
                    host.emit_update_state_changed();
                }
                CheckPostAction::Available { version } => {
                    host.tray_set_update_available(Some(&version));
                    host.emit_update_state_changed();
                }
            }
        });
        true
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
            // 取消任何在途后台检查并递增世代号，防止过期检查结果回写覆盖下载/安装态。
            self.check_generation.fetch_add(1, Ordering::SeqCst);
            if let Some(prev_check) = self.check_cancel.lock().take() {
                prev_check.cancel();
            }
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
                        "安装程序已通过权限确认并进入准备阶段，写入待核验标记并触发主程序优雅退出"
                    );
                    manager.write_pending_update_marker(&release);
                    host.exit();
                }
                Ok(InstallerLaunchResult::Cancelled) => {
                    manager.remove_pending_update_marker();
                    info!(version = %release.version, "用户取消了安装权限确认，恢复为有可用更新状态");
                    *manager.state.write() = UpdateState::Available(release);
                    host.emit_update_state_changed();
                }
                Err(err) => {
                    manager.remove_pending_update_marker();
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

    /// 在应用启动阶段一次性消费 `pending-update.json` 标记，按当前真实版本号核验上次静默安装结果。
    ///
    /// - `current >= target`（且高于合法 `from_version`）：确认升级成功，进入 `UpdateState::JustUpdated` 并清理残留安装包；
    /// - `current < target`：安装未完成，进入 `UpdateState::Failed { stage: Install, .. }` 如实反馈；
    /// - 标记过期/未来时间偏差超 24h 或格式损坏：直接删除丢弃，保持 `Idle`。
    ///
    /// 参数：`state` - 应用状态（用于读取本地化文案与广播状态变更）。
    /// 返回：无。
    pub fn reconcile_pending_update(&self, state: &Arc<AppState>) {
        let marker_path = self.update_dir.join(PENDING_UPDATE_MARKER_FILE);
        let raw = match std::fs::read_to_string(&marker_path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                warn!(path = %marker_path.display(), error = %err, "读取待核验更新标记失败");
                let _ = std::fs::remove_file(&marker_path);
                return;
            }
        };
        // 严格一次性消费：读取后立即删除，避免未来重启重复提示。
        let _ = std::fs::remove_file(&marker_path);

        let marker: PendingUpdateMarker = match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(error = %err, "解析待核验更新标记失败，已丢弃");
                return;
            }
        };
        let now_ms = unix_now_ms();
        if marker.initiated_at_ms == 0
            || now_ms.abs_diff(marker.initiated_at_ms) > PENDING_UPDATE_MAX_AGE_MS
        {
            info!("待核验更新标记时间超出有效窗口，跳过结果提示");
            return;
        }
        let Ok(current_ver) = semver::Version::parse(&self.current_version) else {
            return;
        };
        let Ok(target_ver) = semver::Version::parse(marker.target_version.trim()) else {
            return;
        };
        let from_ver = semver::Version::parse(marker.from_version.trim()).ok();
        let trimmed_url = marker.release_url.trim();
        let safe_url = (!trimmed_url.is_empty()
            && is_allowed_url(trimmed_url, self.allow_loopback_http))
        .then(|| trimmed_url.to_string());

        let next_state = if current_ver >= target_ver
            && from_ver.as_ref().is_some_and(|from| &current_ver > from)
        {
            cleanup_stale_update_files(&self.update_dir, "");
            info!(
                from = %marker.from_version,
                to = %self.current_version,
                "已核验版本升级成功"
            );
            Some(UpdateState::JustUpdated {
                from_version: marker.from_version,
                version: self.current_version.clone(),
                release_url: safe_url,
            })
        } else if current_ver < target_ver {
            let i18n = state.get_i18n_manager();
            let lang = i18n.current_language();
            let message = i18n
                .t(&lang, "updater.installIncomplete")
                .replace("{target}", marker.target_version.trim())
                .replace("{current}", &self.current_version);
            let source = if marker.source.eq_ignore_ascii_case("cnb") {
                UpdateSource::Cnb
            } else {
                UpdateSource::Github
            };
            let target_version = marker.target_version.trim().to_string();
            warn!(
                current = %self.current_version,
                target = %target_version,
                "检测到上次静默安装未完成，仍运行旧版本"
            );
            Some(UpdateState::Failed {
                stage: UpdateFailureStage::Install,
                message,
                release: Some(ReleaseInfo {
                    tag_name: format!("v{target_version}"),
                    version: target_version,
                    source,
                    release_url: safe_url.unwrap_or_default(),
                    published_at: None,
                    notes: String::new(),
                    installer_asset: None,
                }),
            })
        } else {
            None
        };

        if let Some(updated) = next_state {
            let changed = {
                let mut guard = self.state.write();
                if matches!(*guard, UpdateState::Idle) {
                    *guard = updated;
                    true
                } else {
                    false
                }
            };
            if changed {
                state.get_host().emit_update_state_changed();
            }
        }
    }

    /// 确认并收起「刚更新完成」提示态（仅当当前处于 `UpdateState::JustUpdated` 时回到 `Idle`）。
    ///
    /// 参数：`state` - 应用状态。
    /// 返回：无。
    pub fn acknowledge_just_updated(&self, state: &Arc<AppState>) {
        let changed = {
            let mut guard = self.state.write();
            if matches!(*guard, UpdateState::JustUpdated { .. }) {
                *guard = UpdateState::Idle;
                true
            } else {
                false
            }
        };
        if changed {
            state.get_host().emit_update_state_changed();
        }
    }

    /// 写入待核验更新标记（在安装程序通过权限确认、主程序即将退出前尽力落盘，失败仅记告警）。
    ///
    /// 参数：`release` - 即将安装的发布信息。
    /// 返回：无。
    fn write_pending_update_marker(&self, release: &ReleaseInfo) {
        if let Err(err) = std::fs::create_dir_all(&self.update_dir) {
            warn!(dir = %self.update_dir.display(), error = %err, "创建更新标记目录失败");
            return;
        }
        let marker = PendingUpdateMarker {
            from_version: self.current_version.clone(),
            target_version: release.version.clone(),
            release_url: release.release_url.clone(),
            source: match release.source {
                UpdateSource::Cnb => "cnb".to_string(),
                UpdateSource::Github => "github".to_string(),
            },
            initiated_at_ms: unix_now_ms(),
        };
        let payload = match serde_json::to_string(&marker) {
            Ok(json) => json,
            Err(err) => {
                warn!(error = %err, "序列化待核验更新标记失败");
                return;
            }
        };
        let marker_path = self.update_dir.join(PENDING_UPDATE_MARKER_FILE);
        let tmp_path = self
            .update_dir
            .join(format!("{PENDING_UPDATE_MARKER_FILE}.tmp"));
        if let Err(err) = std::fs::write(&tmp_path, payload.as_bytes()) {
            warn!(path = %tmp_path.display(), error = %err, "写入临时更新标记失败");
            return;
        }
        let _ = std::fs::remove_file(&marker_path);
        if let Err(err) = std::fs::rename(&tmp_path, &marker_path) {
            warn!(path = %marker_path.display(), error = %err, "重命名待核验更新标记失败");
            let _ = std::fs::remove_file(&tmp_path);
        }
    }

    /// 尽力清理残留的待核验更新标记文件。
    fn remove_pending_update_marker(&self) {
        let marker_path = self.update_dir.join(PENDING_UPDATE_MARKER_FILE);
        if let Err(err) = std::fs::remove_file(&marker_path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!(path = %marker_path.display(), error = %err, "清理待核验更新标记失败");
        }
    }
}

/// 检查结束释放锁后需执行的宿主副作用指令（仅限本文件内使用）。
enum CheckPostAction {
    /// 无状态变更（后台自动检查静默失败或保持原态），不广播事件。
    None,
    /// 清空托盘新版本标记并广播状态变化。
    ClearTray,
    /// 更新托盘新版本标记并广播状态变化。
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
    state
        .get_host()
        .show_settings_target(crate::core::host::SettingsNavigationTarget::About);
    let updater = state.updater();
    let should_trigger = matches!(
        updater.snapshot(),
        UpdateState::Idle
            | UpdateState::UpToDate { .. }
            | UpdateState::JustUpdated { .. }
            | UpdateState::Failed { release: None, .. }
    );
    if should_trigger {
        updater.check_for_updates(state, CheckTrigger::Manual);
    }
}

/// 将字节数格式化为紧凑人类可读字符串（`B` / `KB` / `MB` / `GB`），供关于页与搜索框共用。
///
/// 参数：`bytes` - 字节总数。
/// 返回：格式化后的紧凑文本（如 `5.5 MB`）。
pub fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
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
        fn show_settings_target(&self, target: crate::core::host::SettingsNavigationTarget) {
            if matches!(target, crate::core::host::SettingsNavigationTarget::About) {
                self.about_opens.fetch_add(1, Ordering::SeqCst);
            }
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
    async fn auto_check_finds_update_silently_updates_tray_without_toast() {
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

        updater.check_for_updates(&state, CheckTrigger::Auto);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;

        assert!(
            host.notifications.lock().is_empty(),
            "自动检查发现新版本不应弹出系统通知"
        );
        assert_eq!(
            host.tray_updates.lock().as_slice(),
            &[Some("0.2.0".to_string())]
        );
        assert!(host.state_events.load(Ordering::SeqCst) >= 1);
        server.abort();
    }

    #[tokio::test]
    async fn auto_check_error_preserves_idle_silently_and_records_failure_backoff() {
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

        let now = unix_now_ms();
        assert!(updater.maybe_auto_check_at(&state, now));
        wait_until(|| updater.schedule.lock().consecutive_failures == 1).await;
        assert!(matches!(updater.snapshot(), UpdateState::Idle));
        assert!(host.notifications.lock().is_empty());
        assert_eq!(
            host.state_events.load(Ordering::SeqCst),
            0,
            "自动检查静默失败不应触发状态闪烁事件"
        );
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

        updater.check_for_updates(&state, CheckTrigger::Auto);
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
    async fn auto_check_skips_within_cooldown_after_manual_check_and_respects_game_mode_and_setting()
     {
        use crate::builtin_plugin::config::general_config::GeneralConfigComponent;
        use crate::core::config::{ConfigManager, GENERAL_CONFIG_ID};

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

        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
        cm.register(Arc::new(GeneralConfigComponent::new(state.get_host_api())))
            .await
            .unwrap();
        state.set_config_manager(cm.clone());

        // 游戏模式下直接跳过
        state.set_game_mode(true);
        let base_now = unix_now_ms();
        assert!(!updater.maybe_auto_check_at(&state, base_now));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        state.set_game_mode(false);

        // 关闭自动检查开关时直接跳过
        cm.apply_settings(
            GENERAL_CONFIG_ID,
            serde_json::json!({ "auto_check_updates": false }),
        )
        .await
        .unwrap();
        assert!(!updater.maybe_auto_check_at(&state, base_now));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 重新开启后，先手动检查成功，12h 内自动检查应跳过
        cm.apply_settings(
            GENERAL_CONFIG_ID,
            serde_json::json!({ "auto_check_updates": true }),
        )
        .await
        .unwrap();
        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(host.notifications.lock().is_empty());

        let after_manual = updater
            .schedule
            .lock()
            .last_success_ms
            .expect("手动检查成功后应记录时间戳");
        assert!(!updater.maybe_auto_check_at(&state, after_manual + 60_000));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 切换通道清空节流后，可立即触发检查
        assert!(updater.on_channel_changed(&state, UpdateChannel::Cnb));
        assert!(updater.maybe_auto_check_at(&state, after_manual + 60_000));
        wait_until(|| hits.load(Ordering::SeqCst) == 2).await;
        server.abort();
    }

    #[test]
    fn auto_check_schedule_enforces_cooldown_backoff_and_clock_rollback() {
        let mut sched = AutoCheckSchedule::default();
        let t0: u64 = 1_700_000_000_000;
        let min_ms = 60_000_u64;
        let hour_ms = 60 * min_ms;

        // 首次立即允许
        assert!(should_run_auto_check(t0, &sched));

        // 成功后 12h 内跳过，满 12h（含休眠跨时）触发
        sched.last_success_ms = Some(t0);
        assert!(!should_run_auto_check(t0 + 12 * hour_ms - 1, &sched));
        assert!(should_run_auto_check(t0 + 12 * hour_ms, &sched));
        assert!(should_run_auto_check(t0 + 15 * hour_ms, &sched));
        // 系统时钟回拨自动解锁
        assert!(should_run_auto_check(t0 - 1_000, &sched));

        // 失败退避：5m → 30m → 2h → 12h
        sched.last_failure_ms = Some(t0 + 12 * hour_ms);
        sched.consecutive_failures = 1;
        let f1 = sched.last_failure_ms.unwrap();
        assert!(!should_run_auto_check(f1 + 5 * min_ms - 1, &sched));
        assert!(should_run_auto_check(f1 + 5 * min_ms, &sched));

        sched.consecutive_failures = 2;
        assert!(!should_run_auto_check(f1 + 30 * min_ms - 1, &sched));
        assert!(should_run_auto_check(f1 + 30 * min_ms, &sched));

        sched.consecutive_failures = 3;
        assert!(!should_run_auto_check(f1 + 2 * hour_ms - 1, &sched));
        assert!(should_run_auto_check(f1 + 2 * hour_ms, &sched));

        sched.consecutive_failures = 4;
        assert!(!should_run_auto_check(f1 + 2 * hour_ms, &sched));
        assert!(should_run_auto_check(f1 + 12 * hour_ms, &sched));

        // 失败态遇到时钟回拨同样解锁
        assert!(should_run_auto_check(f1 - 1, &sched));
    }

    #[tokio::test]
    async fn auto_check_recheck_from_available_is_flicker_free_and_preserves_state_on_error() {
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_clone = mode.clone();
        let payload = b"setup-bytes".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_v1 = make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let body_v2 = make_manifest_json("0.2.1", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new().route(
            "/latest.json",
            get(move || {
                let m = mode_clone.load(Ordering::SeqCst);
                let v1 = body_v1.clone();
                let v2 = body_v2.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    match m {
                        0 => (StatusCode::OK, v1),
                        1 => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
                        _ => (StatusCode::OK, v2),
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

        // 首次发现 0.2.0
        updater.check_for_updates(&state, CheckTrigger::Auto);
        wait_until(
            || matches!(updater.snapshot(), UpdateState::Available(r) if r.version == "0.2.0"),
        )
        .await;

        // 12h 后静默重查失败：在途期间不切入 Checking，失败后保留 Available(0.2.0)
        mode.store(1, Ordering::SeqCst);
        let after_12h = updater.schedule.lock().last_success_ms.unwrap()
            + AUTO_CHECK_INTERVAL.as_millis() as u64;
        assert!(updater.maybe_auto_check_at(&state, after_12h));
        assert!(
            matches!(updater.snapshot(), UpdateState::Available(r) if r.version == "0.2.0"),
            "后台重查在途期间不得闪切 Checking"
        );
        wait_until(|| updater.schedule.lock().consecutive_failures == 1).await;
        assert!(
            matches!(updater.snapshot(), UpdateState::Available(r) if r.version == "0.2.0"),
            "后台重查失败必须保留已有 Available 状态"
        );

        // 5 分钟退避到期后发现 0.2.1：平滑升级至 0.2.1 并清零失败计数
        mode.store(2, Ordering::SeqCst);
        let after_backoff = updater.schedule.lock().last_failure_ms.unwrap() + 5 * 60_000;
        assert!(updater.maybe_auto_check_at(&state, after_backoff));
        wait_until(
            || matches!(updater.snapshot(), UpdateState::Available(r) if r.version == "0.2.1"),
        )
        .await;
        assert_eq!(updater.schedule.lock().consecutive_failures, 0);
        assert_eq!(
            host.tray_updates.lock().last(),
            Some(&Some("0.2.1".to_string()))
        );
        server.abort();
    }

    #[tokio::test]
    async fn manual_check_and_download_cancel_in_flight_auto_check() {
        let slow_first = Arc::new(AtomicUsize::new(0));
        let slow_clone = slow_first.clone();
        let payload = b"setup-bytes".to_vec();
        let payload_clone = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_slow = make_manifest_json("0.2.0", format!("http://{addr}/setup.exe"), &payload);
        let body_fast = make_manifest_json("0.2.2", format!("http://{addr}/setup.exe"), &payload);
        let app = Router::new()
            .route(
                "/latest.json",
                get(move || {
                    let count = slow_clone.fetch_add(1, Ordering::SeqCst);
                    let slow = body_slow.clone();
                    let fast = body_fast.clone();
                    async move {
                        if count == 0 {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            slow
                        } else {
                            fast
                        }
                    }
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
        let (state, _) = build_test_state(updater.clone(), shell);

        // 在途 Auto 检查会被 Manual 立即接管，且慢 Auto 响应不得覆盖 Manual 结果
        updater.check_for_updates(&state, CheckTrigger::Auto);
        tokio::time::sleep(Duration::from_millis(30)).await;
        updater.check_for_updates(&state, CheckTrigger::Manual);
        assert!(matches!(updater.snapshot(), UpdateState::Checking));
        wait_until(
            || matches!(updater.snapshot(), UpdateState::Available(r) if r.version == "0.2.2"),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(260)).await;
        // 同样验证在途 Auto 检查会被 download_and_install 立即取消，不会覆盖下载/安装态。
        let after_12h = updater.schedule.lock().last_success_ms.unwrap()
            + AUTO_CHECK_INTERVAL.as_millis() as u64;
        slow_first.store(0, Ordering::SeqCst);
        assert!(updater.maybe_auto_check_at(&state, after_12h));
        tokio::time::sleep(Duration::from_millis(20)).await;
        updater.download_and_install(&state);
        assert!(
            updater.check_cancel.lock().is_none(),
            "启动下载时必须取消在途后台自动检查"
        );
        wait_until(
            || matches!(updater.snapshot(), UpdateState::Available(r) if r.version == "0.2.2"),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(260)).await;
        assert!(
            matches!(updater.snapshot(), UpdateState::Available(r) if r.version == "0.2.2"),
            "被下载取消的慢 Auto 检查不得回写覆盖"
        );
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
            "components.general-config.fields.auto_check_updates.label",
            "components.general-config.fields.auto_check_updates.note",
            "components.general-config.fields.update_channel.label",
            "components.general-config.fields.update_channel.note",
            "components.general-config.options.update_channel.auto",
            "components.general-config.options.update_channel.cnb",
            "components.general-config.options.update_channel.github",
            "tray.checkUpdate",
            "tray.updateAvailable",
            "updater.installIncomplete",
            "updater.searchBadgeLabel",
            "updater.searchBadgeDownloading",
            "updater.searchBadgeInstalling",
            "updater.searchBadgeDownloadFailed",
            "updater.searchBadgeInstallFailed",
            "updater.searchBadgeUacCancelled",
            "updater.searchBadgeJustUpdated",
            "updater.searchBadgeInstallTooltip",
            "updater.searchBadgeManualTooltip",
            "updater.searchBadgeDownloadingTooltip",
            "updater.searchBadgeCancelTooltip",
            "updater.searchBadgeInstallingTooltip",
            "updater.searchBadgeFailedTooltip",
            "updater.searchBadgeJustUpdatedTooltip",
            "updater.searchBadgeDismissTooltip",
            "updater.searchStripPortableHint",
            "updater.searchStripLinuxHint",
            "updater.searchStripAssetMissingHint",
            "updater.searchStripOpenDownload",
            "updater.searchStripReleaseNotes",
            "updater.searchStripRetry",
            "updater.searchStripManualDownload",
            "settings.aboutPage.editionInstaller",
            "settings.aboutPage.editionPortable",
            "settings.aboutPage.editionStandard",
            "settings.aboutPage.updateTitle",
            "settings.aboutPage.updateIdleHint",
            "settings.aboutPage.updateChecking",
            "settings.aboutPage.updateUpToDate",
            "settings.aboutPage.updateJustUpdated",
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

    #[tokio::test]
    async fn download_and_install_ready_writes_pending_marker_and_uac_cancel_does_not() {
        let payload = b"installer-payload-marker".to_vec();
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
        let (state, host) = build_test_state(updater.clone(), shell.clone());

        updater.check_for_updates(&state, CheckTrigger::Manual);
        wait_until(|| matches!(updater.snapshot(), UpdateState::Available(_))).await;

        // UAC 取消时不应写入待核验标记
        shell.set_installer_launch_outcome(Ok(InstallerLaunchResult::Cancelled));
        updater.download_and_install(&state);
        wait_until(|| {
            !shell.installer_launches.lock().is_empty()
                && matches!(updater.snapshot(), UpdateState::Available(_))
        })
        .await;
        let marker_path = dir.path().join(PENDING_UPDATE_MARKER_FILE);
        assert!(
            !marker_path.exists(),
            "用户取消权限确认后不应写入待核验更新标记"
        );

        // 握手通过准备退出时应写入待核验更新标记
        shell.set_installer_launch_outcome(Ok(InstallerLaunchResult::ReadyForHostExit));
        updater.download_and_install(&state);
        wait_until(|| host.exits.load(Ordering::SeqCst) == 1).await;
        assert!(marker_path.exists(), "退出前应写入 pending-update.json");
        let raw = std::fs::read_to_string(&marker_path).unwrap();
        let marker: PendingUpdateMarker = serde_json::from_str(&raw).unwrap();
        assert_eq!(marker.from_version, "0.1.3");
        assert_eq!(marker.target_version, "0.2.0");
        assert_eq!(
            marker.release_url,
            "https://github.com/1gcat/Hare/releases/tag/v0.2.0"
        );
        server.abort();
    }

    #[tokio::test]
    async fn reconcile_pending_update_marks_just_updated_and_preserves_across_auto_up_to_date() {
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
        let stale_exe = dir.path().join("Hare-0.2.0-windows-x64-setup.exe");
        std::fs::write(&stale_exe, b"old-installer").unwrap();
        let marker = PendingUpdateMarker {
            from_version: "0.1.3".to_string(),
            target_version: "0.2.0".to_string(),
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.0".to_string(),
            source: "github".to_string(),
            initiated_at_ms: unix_now_ms(),
        };
        let marker_path = dir.path().join(PENDING_UPDATE_MARKER_FILE);
        std::fs::write(&marker_path, serde_json::to_string(&marker).unwrap()).unwrap();

        let updater = Arc::new(UpdateManager::new_for_test(
            "0.2.0",
            InstallKind::WindowsInstaller,
            Some("x64"),
            single_endpoint(format!("http://{addr}/latest.json")),
            dir.path().to_path_buf(),
        ));
        let shell = Arc::new(StubShellExecutor::default());
        let (state, host) = build_test_state(updater.clone(), shell);

        updater.reconcile_pending_update(&state);
        assert!(!marker_path.exists(), "待核验标记必须一次性消费删除");
        assert!(!stale_exe.exists(), "升级确认后应清理残留安装包");
        assert!(!updater.has_available_update());
        assert_eq!(
            updater.snapshot(),
            UpdateState::JustUpdated {
                from_version: "0.1.3".to_string(),
                version: "0.2.0".to_string(),
                release_url: Some("https://github.com/1gcat/Hare/releases/tag/v0.2.0".to_string()),
            }
        );

        // 启动 20s 后的后台 Auto 检查返回 UpToDate 时，不得吞掉尚未向用户展示的 JustUpdated，但仍应记下成功时间戳
        let now = unix_now_ms();
        assert!(updater.maybe_auto_check_at(&state, now));
        wait_until(|| updater.schedule.lock().last_success_ms.is_some()).await;
        assert!(
            matches!(updater.snapshot(), UpdateState::JustUpdated { ref version, .. } if version == "0.2.0"),
            "后台 Auto 检查返回 UpToDate 不得覆盖未确认的 JustUpdated 状态"
        );

        // 确认后回到 Idle 并广播事件
        let before_events = host.state_events.load(Ordering::SeqCst);
        updater.acknowledge_just_updated(&state);
        assert_eq!(updater.snapshot(), UpdateState::Idle);
        assert!(host.state_events.load(Ordering::SeqCst) > before_events);
        server.abort();
    }

    #[test]
    fn reconcile_pending_update_detects_incomplete_install_sanitizes_url_and_drops_expired() {
        let dir = tempfile::tempdir().unwrap();
        let marker_path = dir.path().join(PENDING_UPDATE_MARKER_FILE);

        // 1. 当前版本仍低于目标版本且链接指向非白名单域名 → 报告安装未完成并净化恶意 URL
        let incomplete = PendingUpdateMarker {
            from_version: "0.1.3".to_string(),
            target_version: "0.2.0".to_string(),
            release_url: "https://evil.example/hijack".to_string(),
            source: "cnb".to_string(),
            initiated_at_ms: unix_now_ms(),
        };
        std::fs::write(&marker_path, serde_json::to_string(&incomplete).unwrap()).unwrap();

        let updater = Arc::new(UpdateManager::new_for_test(
            "0.1.3",
            InstallKind::WindowsInstaller,
            Some("x64"),
            Vec::new(),
            dir.path().to_path_buf(),
        ));
        let (state, _) = build_test_state(updater.clone(), Arc::new(StubShellExecutor::default()));
        updater.reconcile_pending_update(&state);
        assert!(!marker_path.exists());
        match updater.snapshot() {
            UpdateState::Failed {
                stage: UpdateFailureStage::Install,
                message,
                release: Some(release),
            } => {
                assert!(message.contains("0.2.0") && message.contains("0.1.3"));
                assert_eq!(release.version, "0.2.0");
                assert!(
                    release.release_url.is_empty(),
                    "非白名单 release_url 必须被净化为空"
                );
                assert!(release.installer_asset.is_none());
            }
            other => panic!("期望安装未完成失败态，实际: {other:?}"),
        }

        // 2. 超过 24 小时的过期标记应直接丢弃并删除，保持 Idle
        let expired = PendingUpdateMarker {
            from_version: "0.1.3".to_string(),
            target_version: "0.2.0".to_string(),
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.0".to_string(),
            source: "github".to_string(),
            initiated_at_ms: unix_now_ms().saturating_sub(PENDING_UPDATE_MAX_AGE_MS + 60_000),
        };
        std::fs::write(&marker_path, serde_json::to_string(&expired).unwrap()).unwrap();
        let updater2 = Arc::new(UpdateManager::new_for_test(
            "0.2.0",
            InstallKind::WindowsInstaller,
            Some("x64"),
            Vec::new(),
            dir.path().to_path_buf(),
        ));
        let (state2, _) =
            build_test_state(updater2.clone(), Arc::new(StubShellExecutor::default()));
        updater2.reconcile_pending_update(&state2);
        assert!(!marker_path.exists());
        assert_eq!(updater2.snapshot(), UpdateState::Idle);

        // 3. 伪造远未来时间戳（u64::MAX）同样应被拒绝并删除
        let future_marker = PendingUpdateMarker {
            from_version: "0.1.3".to_string(),
            target_version: "0.2.0".to_string(),
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.0".to_string(),
            source: "github".to_string(),
            initiated_at_ms: u64::MAX,
        };
        std::fs::write(&marker_path, serde_json::to_string(&future_marker).unwrap()).unwrap();
        updater2.reconcile_pending_update(&state2);
        assert!(!marker_path.exists());
        assert_eq!(
            updater2.snapshot(),
            UpdateState::Idle,
            "远未来时间戳标记不得绕过过期校验"
        );

        // 4. 空或非法的 from_version 不得误报升级成功
        let missing_from = PendingUpdateMarker {
            from_version: String::new(),
            target_version: "0.2.0".to_string(),
            release_url: "https://github.com/1gcat/Hare/releases/tag/v0.2.0".to_string(),
            source: "github".to_string(),
            initiated_at_ms: unix_now_ms(),
        };
        std::fs::write(&marker_path, serde_json::to_string(&missing_from).unwrap()).unwrap();
        updater2.reconcile_pending_update(&state2);
        assert!(!marker_path.exists());
        assert_eq!(
            updater2.snapshot(),
            UpdateState::Idle,
            "缺失合法 from_version 的标记不得误判为升级成功"
        );
    }

    #[test]
    fn format_byte_size_formats_units_consistently() {
        assert_eq!(format_byte_size(0), "0 B");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(2048), "2 KB");
        assert_eq!(format_byte_size(5 * 1024 * 1024 + 512 * 1024), "5.5 MB");
        assert_eq!(format_byte_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }
}
