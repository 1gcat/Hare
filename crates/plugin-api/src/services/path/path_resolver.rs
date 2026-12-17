use crate::host::error::HostApiError;
use serde::{Deserialize, Serialize};

/// 已知路径类型枚举，列出所有平台相关的用户目录与应用专用目录（支持跨进程 JSON-RPC 序列化）。
///
/// 使用范围：`PathResolver` 平台实现、`PluginHandle::resolve_path` 及 `host/path.resolve` 协议载荷。
/// 跨进程按 camelCase 枚举名传输，区分默认开放的 `App*` 应用路径与受 `path_external` 权限约束的用户系统路径。
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, Serialize, Deserialize)]
pub enum KnownPath {
    // ========================================================================
    // 系统路径（平台相关，第三方插件需声明 path_external 权限）
    // ========================================================================
    /// 公共开始菜单目录（Windows: C:\ProgramData\Microsoft\Windows\Start Menu，序列化为 `"commonStartMenu"`）
    #[serde(rename = "commonStartMenu")]
    CommonStartMenu,
    /// 当前用户开始菜单目录（Windows: %APPDATA%\Microsoft\Windows\Start Menu，序列化为 `"userStartMenu"`）
    #[serde(rename = "userStartMenu")]
    UserStartMenu,
    /// 当前用户桌面目录（Windows: %USERPROFILE%\Desktop，序列化为 `"userDesktop"`）
    #[serde(rename = "userDesktop")]
    UserDesktop,
    /// 公共桌面目录（Windows: C:\Users\Public\Desktop），存放所有用户共享的桌面快捷方式（序列化为 `"commonDesktop"`）
    #[serde(rename = "commonDesktop")]
    CommonDesktop,
    /// 当前用户 AppData\Roaming 目录（Windows: %APPDATA%，Linux: XDG_CONFIG_HOME / $HOME/.config，序列化为 `"userAppDataRoaming"`）
    #[serde(rename = "userAppDataRoaming")]
    UserAppDataRoaming,
    /// 当前用户本地应用数据目录（Windows: %LOCALAPPDATA%，Linux: XDG_DATA_HOME / $HOME/.local/share，序列化为 `"userAppDataLocal"`）
    #[serde(rename = "userAppDataLocal")]
    UserAppDataLocal,
    /// 当前用户文档目录（Windows: %USERPROFILE%\Documents，Linux: XDG_DOCUMENTS_DIR，序列化为 `"userDocuments"`）
    #[serde(rename = "userDocuments")]
    UserDocuments,
    /// 当前用户下载目录（Windows: %USERPROFILE%\Downloads，Linux: XDG_DOWNLOAD_DIR，序列化为 `"userDownloads"`）
    #[serde(rename = "userDownloads")]
    UserDownloads,
    /// 当前用户主目录（Windows: %USERPROFILE%，Linux: $HOME，序列化为 `"userHome"`）
    #[serde(rename = "userHome")]
    UserHome,

    // ========================================================================
    // 应用路径（Hare 专用，默认对插件开放）
    // ========================================================================
    /// 应用数据根目录（序列化为 `"appDataDir"`）
    /// 标准模式：$HOME/.hare（跨平台统一，通过 dirs::home_dir() 获取）
    /// 便携模式（feature="portable"）：可执行文件所在目录
    #[serde(rename = "appDataDir")]
    AppDataDir,
    /// 日志目录（AppDataDir/logs，序列化为 `"appLogDir"`）
    #[serde(rename = "appLogDir")]
    AppLogDir,
    /// 图标缓存目录（AppDataDir/icons，序列化为 `"appIconCacheDir"`）
    #[serde(rename = "appIconCacheDir")]
    AppIconCacheDir,
    /// 配置目录（AppDataDir/config，序列化为 `"appConfigDir"`）
    #[serde(rename = "appConfigDir")]
    AppConfigDir,
    /// 插件本地缓存目录（AppDataDir/plugin-cache，序列化为 `"appCacheDir"`）
    #[serde(rename = "appCacheDir")]
    AppCacheDir,
}

/// 路径解析器 trait，定义平台原语。
/// 各平台实现通过系统 API 将 KnownPath 枚举映射为实际文件系统路径。
pub trait PathResolver: Send + Sync {
    /// 根据 KnownPath 类型解析实际文件系统路径。
    /// 参数：path - 已知路径类型枚举。
    /// 返回：解析后的路径字符串，失败返回 HostApiError。
    fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError>;
}
