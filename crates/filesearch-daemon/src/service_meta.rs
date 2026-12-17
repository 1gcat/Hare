//! 守护进程所有权元数据（`service.json`）、防静默降级检查、卸载归属策略及便携版 HKLM 卸载项管理。

use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use filesearch_winfs::ServiceOwner;
use serde::{Deserialize, Serialize};

/// 便携版安装服务时登记的 HKLM 卸载注册表子键路径。
#[cfg(windows)]
pub(crate) const UNINSTALL_REG_SUBKEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\HareFileSearchService";

/// 便携版卸载项在 Windows「已安装的应用」中的显示名称。
const UNINSTALL_DISPLAY_NAME: &str = "Hare File Search Service";

/// 便携版卸载项发行方名称。
const UNINSTALL_PUBLISHER: &str = "Hare";

/// `<KnownProgramData>\Hare\FileSearch\service.json` 中持久化的服务所有权元数据。
///
/// 由 `service` 模块在安装/卸载/状态查询时读写，确立安装版与便携版共享单实例服务的唯一归属权威。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ServiceMeta {
    /// 声明当前接管服务的所有者类型（序列化为 `"installer"` 或 `"portable"`）。
    #[serde(with = "owner_serde")]
    pub installed_by: ServiceOwner,
    /// 已安装守护进程的 SemVer 版本号字符串（如 `"1.5.5"`）。
    pub version: String,
    /// 已安装守护进程支持的线协议主版本号。
    pub protocol_version: u32,
}

mod owner_serde {
    use std::str::FromStr;

    use filesearch_winfs::ServiceOwner;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S>(owner: &ServiceOwner, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(owner.as_str())
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<ServiceOwner, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        ServiceOwner::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// 便携版写入 HKLM 卸载项的注册表字段集合（与 Win32 注册表 API 解耦，便于单元测试验证）。
///
/// 仅限本模块与安装/卸载测试使用。
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UninstallEntryValues {
    /// 应用显示名称。
    pub display_name: String,
    /// 语义版本号文本。
    pub display_version: String,
    /// 发布者名称。
    pub publisher: String,
    /// 交互式卸载命令行（由 Windows 设置页面触发）。
    pub uninstall_string: String,
    /// 静默卸载命令行。
    pub quiet_uninstall_string: String,
    /// 显示图标路径（指向已安装的守护进程可执行文件）。
    pub display_icon: String,
}

/// 返回系统受保护的 `service.json` 元数据路径：`<KnownProgramData>\Hare\FileSearch\service.json`。
///
/// 失败时返回错误（例如系统 Known Folder 解析失败）。
#[cfg(windows)]
pub(crate) fn service_meta_path() -> Result<PathBuf> {
    let root = filesearch_winfs::program_data_root()
        .context("resolving KnownProgramData Hare\\FileSearch root")?;
    Ok(root.join("service.json"))
}

/// 从指定路径读取并反序列化 [`ServiceMeta`]；文件不存在时返回 `Ok(None)`。
///
/// 参数：`path` 为 `service.json` 路径。
/// 返回：存在且合法返回 `Ok(Some(meta))`，缺失返回 `Ok(None)`，I/O 或 JSON 损坏返回错误。
pub(crate) fn read_service_meta_at(path: &Path) -> Result<Option<ServiceMeta>> {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let meta: ServiceMeta = serde_json::from_str(&content)
                .with_context(|| format!("parsing service metadata at {}", path.display()))?;
            Ok(Some(meta))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading service metadata at {}", path.display())),
    }
}

/// 将 [`ServiceMeta`] 以仅管理员可写权限（`D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;WD)`）原子写入 `path`。
///
/// 参数：`path` 为目标文件路径；`meta` 为待写入的服务元数据。
/// 返回：成功返回 `Ok(())`；序列化或原子落盘失败返回错误。
#[cfg(windows)]
pub(crate) fn write_service_meta_at(path: &Path, meta: &ServiceMeta) -> Result<()> {
    let json = serde_json::to_string_pretty(meta).context("serializing service metadata")?;
    filesearch_winfs::write_admin_only(path, json.as_bytes())
        .with_context(|| format!("writing service metadata at {}", path.display()))?;
    Ok(())
}

/// 校验当前候选版本 `candidate_version` 是否允许安装覆盖已存在服务（默认禁止静默降级）。
///
/// 参数：`existing` 为现有服务元数据；`candidate_version` 为当前二进制 SemVer 字符串；`force` 为 `true` 时强制放行降级。
/// 返回：允许安装返回 `Ok(())`；拒绝降级或版本号非法时返回错误。
pub(crate) fn check_upgrade_allowed(
    existing: Option<&ServiceMeta>,
    candidate_version: &str,
    force: bool,
) -> Result<()> {
    if force {
        return Ok(());
    }
    let Some(existing) = existing else {
        return Ok(());
    };
    let existing_ver = semver::Version::parse(&existing.version).with_context(|| {
        format!(
            "existing service.json has invalid semver '{}' (use --force to overwrite)",
            existing.version
        )
    })?;
    let candidate_ver = semver::Version::parse(candidate_version)
        .with_context(|| format!("invalid daemon semver '{candidate_version}'"))?;

    if candidate_ver < existing_ver {
        bail!(
            "refusing silent downgrade from installed version {} (owned by {}) to {}; pass --force to override",
            existing_ver,
            existing.installed_by.as_str(),
            candidate_ver
        );
    }
    Ok(())
}

/// 判定在 `--only-if-owner` 约束下本次卸载是否应当执行。
///
/// 参数：`existing` 为已读取的 `service.json` 元数据；`only_if_owner` 为可选所有者过滤条件。
/// 返回：`only_if_owner` 为 `None` 时恒返回 `true`；指定所有者时仅在已有元数据匹配该所有者时返回 `true`。
pub(crate) fn should_uninstall(
    existing: Option<&ServiceMeta>,
    only_if_owner: Option<ServiceOwner>,
) -> bool {
    match only_if_owner {
        None => true,
        Some(required) => existing.is_some_and(|meta| meta.installed_by == required),
    }
}

/// 构造写入 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\HareFileSearchService` 的键值结构。
///
/// 参数：`installed_exe` 为 `<KnownProgramFiles>\Hare\FileSearch\hare-fs-daemon.exe` 绝对路径；`version` 为当前版本号。
/// 返回：规范化后的 [`UninstallEntryValues`]。
#[cfg(any(windows, test))]
pub(crate) fn build_uninstall_entry(installed_exe: &Path, version: &str) -> UninstallEntryValues {
    let exe_str = installed_exe.display().to_string();
    UninstallEntryValues {
        display_name: UNINSTALL_DISPLAY_NAME.to_string(),
        display_version: version.to_string(),
        publisher: UNINSTALL_PUBLISHER.to_string(),
        uninstall_string: format!("\"{exe_str}\" uninstall --interactive"),
        quiet_uninstall_string: format!("\"{exe_str}\" uninstall --silent"),
        display_icon: exe_str,
    }
}

/// 为便携版安装登记系统 HKLM 卸载项，避免用户直接删除便携文件夹后在系统内遗留孤儿服务。
///
/// 参数：`installed_exe` 为服务实际运行的受保护路径；`version` 为当前守护进程版本号。
/// 失败时返回错误（需管理员权限）。
#[cfg(windows)]
pub(crate) fn write_portable_uninstall_entry(installed_exe: &Path, version: &str) -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;

    let values = build_uninstall_entry(installed_exe, version);
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let (key, _) = hklm
        .create_subkey(UNINSTALL_REG_SUBKEY)
        .with_context(|| format!("creating HKLM\\{UNINSTALL_REG_SUBKEY}"))?;

    key.set_value("DisplayName", &values.display_name)?;
    key.set_value("DisplayVersion", &values.display_version)?;
    key.set_value("Publisher", &values.publisher)?;
    key.set_value("UninstallString", &values.uninstall_string)?;
    key.set_value("QuietUninstallString", &values.quiet_uninstall_string)?;
    key.set_value("DisplayIcon", &values.display_icon)?;
    key.set_value("NoModify", &1u32)?;
    key.set_value("NoRepair", &1u32)?;
    Ok(())
}

/// 移除便携版登记的 HKLM 卸载项；若注册表项本就不存在则静默返回 `Ok(())`。
///
/// 失败时返回错误（需管理员权限）。
#[cfg(windows)]
pub(crate) fn remove_portable_uninstall_entry() -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    match hklm.delete_subkey_all(UNINSTALL_REG_SUBKEY) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("deleting HKLM\\{UNINSTALL_REG_SUBKEY}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_refuses_silent_downgrade_unless_forced() {
        let existing = ServiceMeta {
            installed_by: ServiceOwner::Installer,
            version: "1.6.0".into(),
            protocol_version: 1,
        };
        assert!(check_upgrade_allowed(Some(&existing), "1.5.5", false).is_err());
        assert!(check_upgrade_allowed(Some(&existing), "1.5.5", true).is_ok());
        assert!(check_upgrade_allowed(Some(&existing), "1.6.0", false).is_ok());
        assert!(check_upgrade_allowed(Some(&existing), "1.7.0", false).is_ok());
        assert!(check_upgrade_allowed(None, "1.5.5", false).is_ok());
    }

    #[test]
    fn uninstall_only_if_owner_preserves_portable_service_when_installer_uninstalls() {
        let existing = ServiceMeta {
            installed_by: ServiceOwner::Portable,
            version: "1.5.5".into(),
            protocol_version: 1,
        };
        assert!(!should_uninstall(
            Some(&existing),
            Some(ServiceOwner::Installer)
        ));
        assert!(should_uninstall(
            Some(&existing),
            Some(ServiceOwner::Portable)
        ));
        assert!(should_uninstall(Some(&existing), None));
        assert!(!should_uninstall(None, Some(ServiceOwner::Installer)));
        assert!(should_uninstall(None, None));
    }

    #[test]
    fn service_meta_json_roundtrips_installed_by_as_lowercase_string() {
        let meta = ServiceMeta {
            installed_by: ServiceOwner::Portable,
            version: "1.5.5".into(),
            protocol_version: 1,
        };
        let json = serde_json::to_string(&meta).expect("serialize ServiceMeta");
        assert!(json.contains("\"installed_by\":\"portable\""), "{json}");
        assert!(json.contains("\"protocol_version\":1"), "{json}");
        let parsed: ServiceMeta = serde_json::from_str(&json).expect("deserialize ServiceMeta");
        assert_eq!(parsed, meta);

        let dir = std::env::temp_dir().join(format!("hare-fs-meta-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("service.json");
        assert_eq!(read_service_meta_at(&path).expect("missing meta"), None);
        #[cfg(windows)]
        {
            write_service_meta_at(&path, &meta).expect("write_service_meta_at");
            assert_eq!(
                read_service_meta_at(&path).expect("read back meta"),
                Some(meta)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_entry_uses_protected_program_files_path_and_flags() {
        let exe = Path::new(r"C:\Program Files\Hare\FileSearch\hare-fs-daemon.exe");
        let entry = build_uninstall_entry(exe, "1.5.5");
        assert_eq!(entry.display_name, "Hare File Search Service");
        assert_eq!(entry.display_version, "1.5.5");
        assert_eq!(
            entry.uninstall_string,
            r#""C:\Program Files\Hare\FileSearch\hare-fs-daemon.exe" uninstall --interactive"#
        );
        assert_eq!(
            entry.quiet_uninstall_string,
            r#""C:\Program Files\Hare\FileSearch\hare-fs-daemon.exe" uninstall --silent"#
        );
        assert_eq!(
            entry.display_icon,
            r"C:\Program Files\Hare\FileSearch\hare-fs-daemon.exe"
        );
    }
}
