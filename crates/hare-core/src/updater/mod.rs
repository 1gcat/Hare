//! 版本更新检查与升级编排模块。

pub mod download;
pub mod manifest;

/// 当前程序的发行形态（编译期单一权威，不持久化）。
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
/// 返回：`x86_64` 返回 `Some("x64")`，`aarch64` 返回 `Some("arm64")`，其余架构返回 `None`。
pub fn current_arch_label() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("x64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// 经安全校验的 Windows 安装包资产元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerAsset {
    /// 安装包精确文件名（如 `Hare-0.1.4-windows-x64-setup.exe`）。
    pub name: String,
    /// 下载地址（经安全校验）。
    pub download_url: String,
    /// 预期文件字节数（严格大于 0）。
    pub size: u64,
    /// 预期小写 64 位 SHA-256 十六进制摘要。
    pub sha256: String,
}

/// 检测到的可用新版本信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// 规范化语义版本号（不含 `v` 前缀，如 `0.1.4`）。
    pub version: String,
    /// GitHub Release 标签名（如 `v0.1.4`）。
    pub tag_name: String,
    /// GitHub Release 网页地址（经 HTTPS 校验）。
    pub release_url: String,
    /// ISO-8601 发布时间（可选）。
    pub published_at: Option<String>,
    /// 裁剪后的更新说明摘要。
    pub notes: String,
    /// 仅在 `WindowsInstaller` 且匹配到合法安装包资产时为 `Some`。
    pub installer_asset: Option<InstallerAsset>,
}
