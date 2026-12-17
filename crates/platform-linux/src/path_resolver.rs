use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::path::{KnownPath, PathResolver};
#[cfg(not(feature = "portable"))]
use tracing::warn;

#[cfg(feature = "portable")]
use crate::utils::exe_dir;

#[cfg(not(feature = "portable"))]
const APP_DATA_DIR_NAME: &str = ".hare";

/// Linux 路径解析器：应用数据统一 `$HOME/.hare`；系统路径映射到 XDG / 桌面约定。
pub struct LinuxPathResolver;

impl Default for LinuxPathResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxPathResolver {
    pub fn new() -> Self {
        Self
    }

    fn resolve_app_data_dir(&self) -> Result<String, HostApiError> {
        let path_label = format!("{:?}", KnownPath::AppDataDir);
        #[cfg(feature = "portable")]
        {
            let dir = exe_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
            dir.to_str()
                .map(|s| s.to_string())
                .ok_or_else(|| HostApiError::PathResolutionFailed {
                    path: path_label,
                    reason: "便携模式路径转换失败".to_string(),
                })
        }
        #[cfg(not(feature = "portable"))]
        {
            let home = dirs::home_dir().ok_or_else(|| {
                warn!("无法获取用户 Home 目录");
                HostApiError::PathResolutionFailed {
                    path: path_label.clone(),
                    reason: "无法获取用户 Home 目录（dirs::home_dir() 返回 None）".to_string(),
                }
            })?;
            home.join(APP_DATA_DIR_NAME)
                .to_str()
                .map(|s| s.to_string())
                .ok_or_else(|| HostApiError::PathResolutionFailed {
                    path: path_label,
                    reason: "应用数据目录路径转换失败".to_string(),
                })
        }
    }

    fn resolve_app_path_internal(&self, path: KnownPath) -> Result<String, HostApiError> {
        let base = self.resolve_app_data_dir()?;
        let joined = match path {
            KnownPath::AppDataDir => base,
            KnownPath::AppLogDir => format!("{base}/logs"),
            KnownPath::AppIconCacheDir => format!("{base}/icons"),
            KnownPath::AppConfigDir => format!("{base}/config"),
            KnownPath::AppCacheDir => format!("{base}/plugin-cache"),
            _ => unreachable!(),
        };
        Ok(joined)
    }

    /// 将 `dirs` 查询到的用户目录转换为 UTF-8 路径字符串。
    /// 参数：`path` - 已知路径变体；`dir` - 可选目录路径；`reason` - 失败错误原因。
    /// 返回：解析成功返回路径字符串，失败返回 `HostApiError::PathResolutionFailed`。
    fn resolve_user_dir(
        path: KnownPath,
        dir: Option<std::path::PathBuf>,
        reason: &str,
    ) -> Result<String, HostApiError> {
        dir.and_then(|p| p.to_str().map(str::to_string))
            .ok_or_else(|| HostApiError::PathResolutionFailed {
                path: format!("{path:?}"),
                reason: reason.to_string(),
            })
    }
}

impl PathResolver for LinuxPathResolver {
    fn resolve_path(&self, path: KnownPath) -> Result<String, HostApiError> {
        let path_label = format!("{:?}", path);
        match path {
            KnownPath::AppDataDir
            | KnownPath::AppLogDir
            | KnownPath::AppIconCacheDir
            | KnownPath::AppConfigDir
            | KnownPath::AppCacheDir => self.resolve_app_path_internal(path),
            KnownPath::UserDesktop => {
                let desktop =
                    dirs::desktop_dir().or_else(|| dirs::home_dir().map(|h| h.join("Desktop")));
                desktop
                    .and_then(|p| p.to_str().map(|s| s.to_string()))
                    .ok_or_else(|| HostApiError::PathResolutionFailed {
                        path: path_label,
                        reason: "无法解析用户桌面目录".to_string(),
                    })
            }
            KnownPath::CommonDesktop => {
                // Linux 无公共桌面；回退到用户桌面
                self.resolve_path(KnownPath::UserDesktop)
            }
            KnownPath::UserStartMenu => {
                // 映射到用户 applications 目录
                let path = dirs::data_dir()
                    .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
                    .join("applications");
                path.to_str().map(|s| s.to_string()).ok_or_else(|| {
                    HostApiError::PathResolutionFailed {
                        path: path_label,
                        reason: "无法解析用户 applications 目录".to_string(),
                    }
                })
            }
            KnownPath::CommonStartMenu => Ok("/usr/share/applications".to_string()),
            KnownPath::UserAppDataRoaming => Self::resolve_user_dir(
                path,
                dirs::config_dir().or_else(|| dirs::home_dir().map(|h| h.join(".config"))),
                "无法解析 XDG_CONFIG_HOME",
            ),
            KnownPath::UserAppDataLocal => Self::resolve_user_dir(
                path,
                dirs::data_local_dir().or_else(|| dirs::home_dir().map(|h| h.join(".local/share"))),
                "无法解析 XDG_DATA_HOME",
            ),
            KnownPath::UserDocuments => Self::resolve_user_dir(
                path,
                dirs::document_dir().or_else(|| dirs::home_dir().map(|h| h.join("Documents"))),
                "无法解析用户文档目录",
            ),
            KnownPath::UserDownloads => Self::resolve_user_dir(
                path,
                dirs::download_dir().or_else(|| dirs::home_dir().map(|h| h.join("Downloads"))),
                "无法解析用户下载目录",
            ),
            KnownPath::UserHome => {
                Self::resolve_user_dir(path, dirs::home_dir(), "无法解析用户 Home 目录")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 便携模式契约：应用数据目录必须解析到可执行文件所在目录。
    /// 回归：portable feature 若未从 hare-gpui 转发到本 crate，便携包仍写 $HOME/.hare。
    #[test]
    #[cfg(feature = "portable")]
    fn portable_mode_resolves_app_data_to_exe_dir() {
        let resolver = LinuxPathResolver::new();
        let app_data = resolver
            .resolve_path(KnownPath::AppDataDir)
            .expect("便携模式解析应用数据目录应成功");
        let exe_dir = std::env::current_exe()
            .expect("测试进程应有可执行文件路径")
            .parent()
            .expect("可执行文件路径应有父目录")
            .to_string_lossy()
            .to_string();
        assert_eq!(app_data, exe_dir);
    }

    /// 标准模式契约：应用数据目录为 $HOME/.hare。
    #[test]
    #[cfg(not(feature = "portable"))]
    fn standard_mode_resolves_app_data_to_home() {
        let resolver = LinuxPathResolver::new();
        let app_data = resolver
            .resolve_path(KnownPath::AppDataDir)
            .expect("标准模式解析应用数据目录应成功");
        let home = dirs::home_dir().expect("测试环境应有 Home 目录");
        let expected = home.join(APP_DATA_DIR_NAME).to_string_lossy().to_string();
        assert_eq!(app_data, expected);
    }
}
