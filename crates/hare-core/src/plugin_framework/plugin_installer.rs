//! PluginInstaller — 插件安装/验证。
//!
//! 从 PluginManager 中提取的安装职责域，负责 zip/目录暂存（`.staging-<id>-<uuid>`）、
//! 三重 Zip Bomb 流式限制、符号链接/保留名/NTFS ADS 防护与安装目录完整性校验。
//! 安装目录枚举由 plugin-host 提供（安装事实的唯一权威）。

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use hare_plugin_host::manager::{resolve_plugin_command, validate_manifest};
use hare_plugin_protocol::package::{
    find_single_root_prefix, normalize_archive_entry_path, path_to_slash,
    validate_relative_package_path, verify_zip_central_directory, MAX_MANIFEST_BYTES,
    MAX_SINGLE_FILE_BYTES, MAX_TOTAL_EXTRACTED_BYTES, MAX_ZIP_ENTRIES,
};
use hare_plugin_protocol::validate::{
    validate_manifest_structure, validate_plugin_id as protocol_validate_plugin_id,
    ManifestValidationOptions,
};
use hare_plugin_protocol::{protocol_version_compatible, Manifest, PROTOCOL_VERSION};
use tracing::{info, warn};
use walkdir::WalkDir;

use super::plugin_info::InstallError;

/// 原子暂存目录名前缀（启动期自动清扫孤儿目录）。
pub(crate) const STAGING_DIR_PREFIX: &str = ".staging-";
/// 覆盖升级旧版备份目录名前缀。
pub(crate) const BACKUP_DIR_PREFIX: &str = ".backup-";

/// 已完成解压/复制与安全校验的暂存插件产物。
///
/// 由 `PluginInstaller::stage_from_zip` / `stage_from_dir` 产出，
/// 交由 `PluginManager::install` 或 `install_from_*` 执行原子迁入或失败清理。
pub(crate) struct StagedPlugin {
    /// 已通过正则校验的插件唯一标识。
    pub(crate) plugin_id: String,
    /// 位于 `plugins_dir` 下的 `.staging-<id>-<uuid>` 暂存目录路径。
    pub(crate) staging_dir: PathBuf,
}

/// 暂存目录 RAII 清理守卫：在 `defuse()` 前发生任何提前返回或错误时自动删除 `.staging-*`。
struct StagingGuard {
    /// 待清理的暂存目录路径；调用 `defuse()` 后置为 `None`。
    path: Option<PathBuf>,
}

impl StagingGuard {
    /// 创建已武装的暂存目录清理守卫。
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// 读取当前守卫托管的暂存目录路径。
    fn path(&self) -> &Path {
        self.path.as_deref().expect("StagingGuard 已解除武装")
    }

    /// 解除自动清理并返回暂存目录路径所有权。
    fn defuse(mut self) -> PathBuf {
        self.path.take().expect("StagingGuard 已解除武装")
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.path.take() {
            if dir.exists() {
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    warn!("清理失败暂存目录 {} 失败: {}", dir.display(), e);
                }
            }
        }
    }
}

/// 插件安装器，封装 zip/目录暂存、安全校验与孤儿暂存清理逻辑。
pub(crate) struct PluginInstaller {
    /// 插件安装根目录。
    plugins_dir: PathBuf,
}

impl PluginInstaller {
    /// 创建安装器，指定插件根目录。
    pub(crate) fn new(plugins_dir: PathBuf) -> Self {
        Self { plugins_dir }
    }

    /// 清理插件根目录下遗留的 `.staging-*` 孤儿暂存目录（启动期调用，幂等）。
    ///
    /// 参数：`plugins_dir` - 插件安装根目录。
    /// 返回：无（单个条目清理失败仅记录告警，不阻断启动）。
    pub(crate) fn cleanup_orphaned_staging(plugins_dir: &Path) {
        let Ok(entries) = std::fs::read_dir(plugins_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with(STAGING_DIR_PREFIX) {
                continue;
            }
            let path = entry.path();
            let res = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            match res {
                Ok(()) => info!("启动期已清理孤儿暂存目录: {}", path.display()),
                Err(e) => warn!("启动期清理孤儿暂存目录 {} 失败: {}", path.display(), e),
            }
        }
    }

    /// 将 `.zip` 插件包安全解压到 `plugins_dir/.staging-<id>-<uuid>` 并完成全量校验。
    ///
    /// 强制执行：条目数 ≤ 2,000、`manifest.toml` ≤ 256 KiB、流式 `Read::take` 实测单文件 ≤ 64 MiB、
    /// 全包总计 ≤ 256 MiB，拒绝符号链接、路径遍历、NTFS ADS `:`、控制字符及 Windows 保留设备名；
    /// 任意步骤失败自动清理 `.staging-*` 目录。
    ///
    /// 参数：`zip_path` - 待安装 `.zip` 归档路径。
    /// 返回：校验通过的 `StagedPlugin`；失败返回 `InstallError`。
    pub(crate) fn stage_from_zip(&self, zip_path: &Path) -> Result<StagedPlugin, InstallError> {
        let file = std::fs::File::open(zip_path)?;
        let mut archive = zip::ZipArchive::new(file)?;

        let (inspected_manifest, common_prefix) = read_zip_manifest(zip_path, &mut archive)?;
        let plugin_id = inspected_manifest.plugin.id.clone();
        validate_plugin_id(&plugin_id)?;

        std::fs::create_dir_all(&self.plugins_dir)?;
        let staging_dir = self.plugins_dir.join(format!(
            "{STAGING_DIR_PREFIX}{plugin_id}-{}",
            uuid::Uuid::new_v4()
        ));
        let guard = StagingGuard::new(staging_dir);
        std::fs::create_dir_all(guard.path())?;

        let mut total_extracted: u64 = 0;
        let mut seen_paths: HashSet<String> = HashSet::with_capacity(archive.len());

        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let raw_name = entry.name()?.into_owned();

            if is_zip_entry_symlink(&entry) {
                return Err(InstallError::Manifest(format!(
                    "symlinks not allowed in zip: {raw_name}"
                )));
            }

            let Some((rel_path, canonical_key)) =
                normalize_archive_entry_path(&raw_name, common_prefix.as_deref())
                    .map_err(InstallError::Manifest)?
            else {
                continue;
            };

            if !seen_paths.insert(canonical_key) {
                return Err(InstallError::Manifest(format!(
                    "duplicate or case-colliding zip entry: {raw_name}"
                )));
            }

            let out_path = guard.path().join(&rel_path);
            if entry.is_dir() {
                if out_path.is_file() {
                    return Err(InstallError::Manifest(format!(
                        "directory entry collides with existing file in zip: {raw_name}"
                    )));
                }
                std::fs::create_dir_all(&out_path)?;
            } else {
                if out_path.exists() {
                    return Err(InstallError::Manifest(format!(
                        "duplicate or colliding file path in zip: {raw_name}"
                    )));
                }
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let remaining_total = MAX_TOTAL_EXTRACTED_BYTES.saturating_sub(total_extracted);
                let file_limit = MAX_SINGLE_FILE_BYTES.min(remaining_total);
                let mut out_file = std::fs::File::create(&out_path)?;
                let written = copy_bounded(&mut entry, &mut out_file, file_limit).map_err(|e| {
                    match e {
                        BoundedCopyError::LimitExceeded => InstallError::Manifest(format!(
                            "zip entry '{}' exceeds extraction size limit (single <= {} MiB, total <= {} MiB)",
                            raw_name,
                            MAX_SINGLE_FILE_BYTES / (1024 * 1024),
                            MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024),
                        )),
                        BoundedCopyError::Io(io_err) => InstallError::Io(io_err),
                    }
                })?;
                total_extracted = total_extracted.saturating_add(written);
            }
        }

        verify_install_dir(guard.path())?;
        // 复核落盘后的实际 manifest.toml，确保磁盘清单与预检清单完全一致后再执行 validate_manifest。
        let mut disk_manifest = read_dir_manifest(guard.path())?;
        if disk_manifest.plugin.id != plugin_id
            || disk_manifest.permissions != inspected_manifest.permissions
            || disk_manifest.plugin.protocol_version != inspected_manifest.plugin.protocol_version
        {
            return Err(InstallError::Manifest(
                "extracted manifest.toml does not match inspected package manifest".into(),
            ));
        }
        validate_manifest(&mut disk_manifest, guard.path())
            .map_err(|e| InstallError::Manifest(e.to_string()))?;

        let staging_dir = guard.defuse();
        Ok(StagedPlugin {
            plugin_id,
            staging_dir,
        })
    }

    /// 将本地插件目录安全复制到 `plugins_dir/.staging-<id>-<uuid>` 并完成全量校验。
    ///
    /// 复制过程不跟随符号链接，遇到任意符号链接或非法路径段立即拒绝并清理暂存目录。
    ///
    /// 参数：`source_dir` - 本地插件源目录路径。
    /// 返回：校验通过的 `StagedPlugin`；失败返回 `InstallError`。
    pub(crate) fn stage_from_dir(&self, source_dir: &Path) -> Result<StagedPlugin, InstallError> {
        let src_meta = std::fs::symlink_metadata(source_dir)?;
        if src_meta.file_type().is_symlink() {
            return Err(InstallError::Manifest(format!(
                "source directory itself cannot be a symlink: {}",
                source_dir.display()
            )));
        }

        let mut manifest = read_dir_manifest(source_dir)?;
        let plugin_id = manifest.plugin.id.clone();
        validate_plugin_id(&plugin_id)?;

        std::fs::create_dir_all(&self.plugins_dir)?;
        let staging_dir = self.plugins_dir.join(format!(
            "{STAGING_DIR_PREFIX}{plugin_id}-{}",
            uuid::Uuid::new_v4()
        ));
        let guard = StagingGuard::new(staging_dir);
        std::fs::create_dir_all(guard.path())?;

        copy_dir_recursive(source_dir, guard.path())?;
        verify_install_dir(guard.path())?;
        validate_manifest(&mut manifest, guard.path())
            .map_err(|e| InstallError::Manifest(e.to_string()))?;

        let staging_dir = guard.defuse();
        Ok(StagedPlugin {
            plugin_id,
            staging_dir,
        })
    }

    /// 从 .zip 文件原子安装插件到 `plugins_dir/<plugin_id>/`（若已存在返回 `AlreadyInstalled`）。
    ///
    /// 参数：`zip_path` - 待安装 `.zip` 路径。
    /// 返回：成功返回最终安装目录；已安装或校验失败返回 `InstallError`（无残留 `.staging-*`）。
    #[cfg(test)]
    pub(crate) fn install_from_zip(&self, zip_path: &Path) -> Result<PathBuf, InstallError> {
        let staged = self.stage_from_zip(zip_path)?;
        self.commit_staged_fresh(staged)
    }

    /// 从目录原子安装插件到 `plugins_dir/<plugin_id>/`（若已存在返回 `AlreadyInstalled`）。
    ///
    /// 参数：`source_dir` - 待安装源目录路径。
    /// 返回：成功返回最终安装目录；已安装或校验失败返回 `InstallError`（无残留 `.staging-*`）。
    #[cfg(test)]
    pub(crate) fn install_from_dir(&self, source_dir: &Path) -> Result<PathBuf, InstallError> {
        let staged = self.stage_from_dir(source_dir)?;
        self.commit_staged_fresh(staged)
    }

    /// 将已校验的暂存目录原子迁入最终目录（仅限非覆盖安装路径）。
    #[cfg(test)]
    fn commit_staged_fresh(&self, staged: StagedPlugin) -> Result<PathBuf, InstallError> {
        let guard = StagingGuard::new(staged.staging_dir);
        let target_dir = self.plugins_dir.join(&staged.plugin_id);
        if target_dir.exists() {
            return Err(InstallError::AlreadyInstalled(staged.plugin_id));
        }
        std::fs::rename(guard.path(), &target_dir)?;
        let _ = guard.defuse();
        Ok(target_dir)
    }

    /// 返回前校验 id 格式：调用方会在完整加载前使用该 id 判定是否已安装，必须先拦截非法 id。
    pub(crate) fn plugin_id_of(&self, source_path: &Path) -> Result<String, InstallError> {
        let plugin_id = self.read_package_manifest(source_path)?.plugin.id;
        validate_plugin_id(&plugin_id)?;
        Ok(plugin_id)
    }

    /// 读取插件包的 manifest（zip 或插件目录），不执行安装、不校验可执行文件存在性。
    /// 仅供只需读取元数据的内部调用使用；面向用户的安装预检请使用 `inspect_package_manifest`。
    pub(crate) fn read_package_manifest(
        &self,
        source_path: &Path,
    ) -> Result<Manifest, InstallError> {
        if source_path.is_dir() {
            read_dir_manifest(source_path)
        } else {
            let file = std::fs::File::open(source_path)?;
            let mut archive = zip::ZipArchive::new(file)?;
            Ok(read_zip_manifest(source_path, &mut archive)?.0)
        }
    }

    /// 面向安装确认页的完整包预检：解析 manifest、校验结构与当前 OS 兼容性，
    /// 并提前验证 `runtime.command` 可执行文件真实存在于目标目录或 `.zip` 条目中。
    ///
    /// 参数：`source_path` - 用户选择的 `.zip` 文件或本地插件目录。
    /// 返回：通过预检的 `Manifest`；结构非法、不支持当前 OS 或缺失可执行文件返回 `InstallError::Manifest`。
    pub(crate) fn inspect_package_manifest(
        &self,
        source_path: &Path,
    ) -> Result<Manifest, InstallError> {
        if source_path.is_dir() {
            let src_meta = std::fs::symlink_metadata(source_path)?;
            if src_meta.file_type().is_symlink() {
                return Err(InstallError::Manifest(format!(
                    "source directory itself cannot be a symlink: {}",
                    source_path.display()
                )));
            }
            let manifest = read_dir_manifest(source_path)?;
            validate_manifest_for_current_os(&manifest)?;
            verify_dir_contains_command(source_path, &manifest.runtime.command)?;
            Ok(manifest)
        } else {
            let file = std::fs::File::open(source_path)?;
            let mut archive = zip::ZipArchive::new(file)?;
            let (manifest, common_prefix) = read_zip_manifest(source_path, &mut archive)?;
            validate_manifest_for_current_os(&manifest)?;
            verify_zip_contains_command(&mut archive, common_prefix.as_deref(), &manifest)?;
            Ok(manifest)
        }
    }
}

/// 校验 manifest 结构、插件 ID 及当前操作系统兼容性（预检与暂存共用）。
fn validate_manifest_for_current_os(manifest: &Manifest) -> Result<(), InstallError> {
    validate_plugin_id(&manifest.plugin.id)?;
    let report = validate_manifest_structure(
        manifest,
        ManifestValidationOptions {
            require_current_os: true,
        },
    );
    if let Some(first_err) = report.errors.into_iter().next() {
        return Err(InstallError::Manifest(first_err));
    }
    Ok(())
}

/// 在不解压到磁盘的情况下校验 `.zip` 归档内是否存在 `manifest.runtime.command` 对应的常规文件条目。
///
/// 在 Windows 平台支持无扩展名命令匹配 `<command>.exe`；拒绝目录条目冒充可执行文件。
fn verify_zip_contains_command(
    archive: &mut zip::ZipArchive<std::fs::File>,
    common_prefix: Option<&str>,
    manifest: &Manifest,
) -> Result<(), InstallError> {
    let safe_rel = validate_relative_package_path(&manifest.runtime.command)
        .map_err(InstallError::Manifest)?;
    let target_key = path_to_slash(&safe_rel).to_ascii_lowercase();
    #[cfg(windows)]
    let fallback_exe_key = if safe_rel.extension().is_none() {
        Some(format!("{target_key}.exe"))
    } else {
        None
    };
    #[cfg(not(windows))]
    let fallback_exe_key: Option<String> = None;

    let mut found_file = false;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let raw_name = entry.name()?;
        let Some((_rel, canonical_key)) = normalize_archive_entry_path(&raw_name, common_prefix)
            .map_err(InstallError::Manifest)?
        else {
            continue;
        };
        let matches_cmd = canonical_key == target_key
            || fallback_exe_key
                .as_deref()
                .is_some_and(|fb| canonical_key == fb);
        if matches_cmd {
            if entry.is_dir() {
                return Err(InstallError::Manifest(format!(
                    "runtime.command '{}' is a directory, not a regular file",
                    manifest.runtime.command
                )));
            }
            found_file = true;
            break;
        }
    }
    if !found_file {
        return Err(InstallError::MissingExecutable {
            command: manifest.runtime.command.clone(),
        });
    }
    Ok(())
}

/// 校验本地插件目录内是否存在合法且不逃逸的 `runtime.command` 常规文件，并精确区分「文件缺失」与其他安全/格式错误。
///
/// 参数：`source_dir` - 本地插件根目录；`raw_command` - 清单中声明的 `runtime.command` 原始相对路径。
/// 返回：解析校验通过返回 `Ok(())`；文件缺失返回 `InstallError::MissingExecutable`，非法路径/越界/目录冒充返回 `InstallError::Manifest`。
fn verify_dir_contains_command(source_dir: &Path, raw_command: &str) -> Result<(), InstallError> {
    let safe_rel = validate_relative_package_path(raw_command).map_err(InstallError::Manifest)?;
    match resolve_plugin_command(source_dir, raw_command) {
        Ok(_) => Ok(()),
        Err(err) => {
            let direct_missing = std::fs::symlink_metadata(source_dir.join(&safe_rel)).is_err();
            #[cfg(windows)]
            let fallback_missing = if safe_rel.extension().is_none() {
                let mut with_exe = safe_rel.as_os_str().to_os_string();
                with_exe.push(".exe");
                std::fs::symlink_metadata(source_dir.join(PathBuf::from(with_exe))).is_err()
            } else {
                true
            };
            #[cfg(not(windows))]
            let fallback_missing = true;

            if direct_missing && fallback_missing {
                Err(InstallError::MissingExecutable {
                    command: raw_command.to_string(),
                })
            } else {
                Err(InstallError::Manifest(err.to_string()))
            }
        }
    }
}

/// 判断源目录相对路径是否属于应忽略的开发期顶层目录（`target/` 或 `.git/`），与 `hare plugins pack` 保持一致。
fn is_ignored_source_dir_entry(relative: &Path) -> bool {
    relative
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .is_some_and(|first| first == "target" || first == ".git")
}

// ── 私有辅助函数 ─────────────────────────────────────────────────

/// 有界流式复制错误类型（区分流超限与底层 IO 错误）。
enum BoundedCopyError {
    /// 实际解压/读取字节数超过预设上限。
    LimitExceeded,
    /// 底层读写 IO 错误。
    Io(std::io::Error),
}

/// 从 `reader` 流式复制至 `writer`，严格以实际读取字节数强制 `limit` 上限（绝不信任头部声明大小）。
///
/// 参数：`reader` - 输入流；`writer` - 输出流；`limit` - 允许写入的最大字节数。
/// 返回：实际写入字节数；超出 `limit` 返回 `BoundedCopyError::LimitExceeded`。
fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    limit: u64,
) -> Result<u64, BoundedCopyError> {
    let mut limited = reader.take(limit.saturating_add(1));
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = limited.read(&mut buf).map_err(BoundedCopyError::Io)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > limit {
            return Err(BoundedCopyError::LimitExceeded);
        }
        writer.write_all(&buf[..n]).map_err(BoundedCopyError::Io)?;
    }
    Ok(total)
}

/// 校验插件 ID 符合反向域名格式及长度上限（委托 `hare_plugin_protocol::validate` 单一权威）。
///
/// 必须在 `plugins_dir.join(plugin_id)` 之前调用：install 路径在 load 阶段
/// 之前不会校验 manifest，含 `/`/`..` 的恶意 ID 会让 join/create_dir_all
/// 逃出 plugins_dir，且回滚 `remove_dir_all` 会删除逃逸目录。
///
/// 参数：`id` - 待校验插件 ID。
/// 返回：合法返回 `Ok(())`，否则返回 `InstallError::Manifest`。
pub(crate) fn validate_plugin_id(id: &str) -> Result<(), InstallError> {
    protocol_validate_plugin_id(id).map_err(InstallError::Manifest)
}

/// 解析 `manifest.toml` 文本并校验可选 `plugin.protocolVersion` 主版本兼容性。
///
/// 参数：`content` - `manifest.toml` UTF-8 文本内容。
/// 返回：反序列化且协议版本兼容的 `Manifest`；语法非法或协议版本不兼容返回 `InstallError::Manifest`。
fn parse_and_check_protocol_version(content: &str) -> Result<Manifest, InstallError> {
    let manifest: Manifest = toml::from_str(content)
        .map_err(|e| InstallError::Manifest(format!("invalid manifest: {}", e)))?;
    if let Some(proto_ver) = manifest.plugin.protocol_version.as_deref() {
        if !protocol_version_compatible(proto_ver, PROTOCOL_VERSION) {
            return Err(InstallError::Manifest(format!(
                "unsupported plugin.protocolVersion '{proto_ver}' (host protocol is '{PROTOCOL_VERSION}')"
            )));
        }
    }
    Ok(manifest)
}

/// 从本地目录有界读取 `manifest.toml`（拒绝符号链接与超过 `MAX_MANIFEST_BYTES` 的文件）。
///
/// 参数：`source_dir` - 本地插件源目录。
/// 返回：解析后的 `Manifest`；缺失、符号链接、超限、协议不兼容或格式非法返回 `InstallError`。
fn read_dir_manifest(source_dir: &Path) -> Result<Manifest, InstallError> {
    let manifest_path = source_dir.join("manifest.toml");
    let meta =
        std::fs::symlink_metadata(&manifest_path).map_err(|_| InstallError::MissingManifest {
            source_kind: "source directory".into(),
        })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(InstallError::Manifest(
            "manifest.toml in source directory must be a regular file (symlinks not allowed)"
                .into(),
        ));
    }
    let file = std::fs::File::open(&manifest_path)?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(InstallError::Manifest(format!(
            "manifest.toml exceeds maximum allowed size ({} bytes)",
            MAX_MANIFEST_BYTES
        )));
    }
    let content = String::from_utf8(bytes)
        .map_err(|e| InstallError::Manifest(format!("manifest.toml is not valid UTF-8: {e}")))?;
    parse_and_check_protocol_version(&content)
}

/// 判断 zip 条目是否为符号链接（同时检查 `zip` 库的 `is_symlink()` 与 Unix mode `S_IFLNK`）。
fn is_zip_entry_symlink<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> bool {
    entry.is_symlink()
        || entry
            .unix_mode()
            .is_some_and(|m| (m & 0o170000) == 0o120000)
}

/// 读取 zip 内 `manifest.toml` 与公共根目录前缀（先扫描条目数 ≤ 2,000 与重名/大小写碰撞，再有界读取 ≤ 256 KiB）。
///
/// 同时支持根目录直接包含 `manifest.toml` 与单层包装目录 `<prefix>/manifest.toml`；
/// 拒绝包含重复或大小写碰撞路径（如双 `manifest.toml` 或 `manifest.toml` + `Manifest.toml`）的归档。
/// 参数：`zip_path` - zip 文件路径（用于报错定位）；`archive` - 已打开的 zip 归档。
/// 返回：`(Manifest, common_prefix)`；条目超限、存在重复/大小写碰撞、未找到清单、清单超限、协议不兼容或非法返回 `InstallError`。
fn read_zip_manifest(
    zip_path: &Path,
    archive: &mut zip::ZipArchive<std::fs::File>,
) -> Result<(Manifest, Option<String>), InstallError> {
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(InstallError::Manifest(format!(
            "zip archive contains {} entries, exceeding limit of {}",
            archive.len(),
            MAX_ZIP_ENTRIES
        )));
    }
    let mut cd_file = std::fs::File::open(zip_path)?;
    verify_zip_central_directory(
        &mut cd_file,
        archive.central_directory_start(),
        archive.len(),
    )
    .map_err(InstallError::Manifest)?;

    let mut raw_names = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let raw_name = entry.name()?.into_owned();
        if raw_name.chars().any(|c| c.is_control()) {
            return Err(InstallError::Manifest(format!(
                "control character in zip entry name: {raw_name}"
            )));
        }
        raw_names.push(raw_name);
    }

    let common_prefix = find_single_root_prefix(&raw_names);
    let mut seen_keys: HashSet<String> = HashSet::with_capacity(raw_names.len());
    let mut manifest_indices: Vec<usize> = Vec::new();

    for (idx, raw_name) in raw_names.iter().enumerate() {
        let Some((_rel_path, canonical_key)) =
            normalize_archive_entry_path(raw_name, common_prefix.as_deref())
                .map_err(InstallError::Manifest)?
        else {
            continue;
        };
        if !seen_keys.insert(canonical_key.clone()) {
            return Err(InstallError::Manifest(format!(
                "duplicate or case-colliding zip entry: {raw_name}"
            )));
        }
        if canonical_key.eq_ignore_ascii_case("manifest.toml") {
            manifest_indices.push(idx);
        }
    }

    if manifest_indices.is_empty() {
        return Err(InstallError::MissingManifest {
            source_kind: format!("zip: {}", zip_path.to_string_lossy()),
        });
    }
    if manifest_indices.len() > 1 {
        return Err(InstallError::Manifest(format!(
            "multiple manifest.toml entries in zip: {}",
            zip_path.to_string_lossy()
        )));
    }

    let mut entry = archive.by_index(manifest_indices[0])?;
    if entry.is_dir() || is_zip_entry_symlink(&entry) {
        return Err(InstallError::Manifest(
            "manifest.toml in zip must be a regular file".into(),
        ));
    }

    let mut buf = Vec::new();
    (&mut entry)
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(InstallError::Manifest(format!(
            "manifest.toml exceeds maximum allowed size ({} bytes)",
            MAX_MANIFEST_BYTES
        )));
    }
    let manifest_content = String::from_utf8(buf)
        .map_err(|e| InstallError::Manifest(format!("manifest.toml is not valid UTF-8: {e}")))?;

    let manifest = parse_and_check_protocol_version(&manifest_content)?;
    Ok((manifest, common_prefix))
}

/// 校验安装目录内无符号链接和路径遍历（使用 walkdir 递归遍历）。
fn verify_install_dir(target_dir: &Path) -> Result<(), InstallError> {
    let canonical_target = target_dir
        .canonicalize()
        .map_err(|e| InstallError::Manifest(format!("cannot canonicalize target dir: {}", e)))?;

    for entry in WalkDir::new(target_dir).follow_links(false) {
        let entry = entry.map_err(|e| InstallError::Manifest(format!("walk error: {}", e)))?;
        let path = entry.path();

        if entry.file_type().is_symlink() {
            return Err(InstallError::Manifest(format!(
                "symlinks not allowed: {}",
                path.display()
            )));
        }

        let canonical = path.canonicalize().map_err(|e| {
            InstallError::Manifest(format!("cannot canonicalize {}: {}", path.display(), e))
        })?;
        if !canonical.starts_with(&canonical_target) {
            return Err(InstallError::Manifest(format!(
                "path traversal detected: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// 递归复制目录（不跟随符号链接，自动跳过顶层 `target/` 与 `.git/` 并强制条目数与字节上限）。
///
/// 参数：`src` - 源目录；`dst` - 目标暂存目录。
/// 返回：全部常规文件与子目录复制完成返回 `Ok(())`；遇到符号链接、保留名、超限或 IO 错误返回 `Err`。
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), InstallError> {
    let mut entry_count: usize = 0;
    let mut total_bytes: u64 = 0;

    let walker = WalkDir::new(src)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry
                .path()
                .strip_prefix(src)
                .map(|rel| !is_ignored_source_dir_entry(rel))
                .unwrap_or(true)
        });

    for entry in walker {
        let entry = entry.map_err(|e| InstallError::Manifest(format!("walk source dir: {e}")))?;
        if entry.file_type().is_symlink() {
            return Err(InstallError::Manifest(format!(
                "symlinks not allowed in source directory: {}",
                entry.path().display()
            )));
        }
        let relative = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| InstallError::Manifest(format!("strip prefix failed: {e}")))?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        entry_count = entry_count.saturating_add(1);
        if entry_count > MAX_ZIP_ENTRIES {
            return Err(InstallError::Manifest(format!(
                "source directory exceeds maximum entry limit ({MAX_ZIP_ENTRIES})"
            )));
        }
        let rel_str = relative.to_string_lossy();
        let safe_rel = validate_relative_package_path(&rel_str).map_err(InstallError::Manifest)?;
        let dst_path = dst.join(&safe_rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&dst_path)?;
        } else if entry.file_type().is_file() {
            let meta = std::fs::symlink_metadata(entry.path())?;
            let size = meta.len();
            if size > MAX_SINGLE_FILE_BYTES {
                return Err(InstallError::Manifest(format!(
                    "source file '{}' exceeds single-file limit ({} MiB)",
                    rel_str,
                    MAX_SINGLE_FILE_BYTES / (1024 * 1024),
                )));
            }
            total_bytes = total_bytes.saturating_add(size);
            if total_bytes > MAX_TOTAL_EXTRACTED_BYTES {
                return Err(InstallError::Manifest(format!(
                    "source directory exceeds total size limit ({} MiB)",
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024),
                )));
            }
            if let Some(parent) = dst_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(entry.path(), &dst_path)?;
        } else {
            return Err(InstallError::Manifest(format!(
                "unsupported special file in source directory: {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_plugin_id;
    use super::PluginInstaller;
    use std::fs::File;
    use std::io::Write as _;

    /// 测试用最小合法 manifest（[plugin] 必需字段；runtime/components/ui/icon 均走默认）。
    const SAMPLE_MANIFEST: &str = r#"
[plugin]
id = "com.example.sample"
name = "Sample Plugin"
version = "1.2.3"
description = "预检测试插件"
author = "tester"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows"]
priority = 100

[components]
provides = ["data_source"]
"#;

    #[test]
    fn read_package_manifest_from_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("manifest.toml"), SAMPLE_MANIFEST).unwrap();
        let installer = PluginInstaller::new(dir.path().join("plugins"));

        let manifest = installer.read_package_manifest(dir.path()).unwrap();
        assert_eq!(manifest.plugin.id, "com.example.sample");
        assert_eq!(manifest.plugin.name, "Sample Plugin");
        assert_eq!(manifest.plugin.version, "1.2.3");
    }

    #[test]
    fn read_package_manifest_from_zip() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("sample.zip");
        let file = File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("manifest.toml", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(SAMPLE_MANIFEST.as_bytes()).unwrap();
        writer.finish().unwrap();
        let installer = PluginInstaller::new(dir.path().join("plugins"));

        let manifest = installer.read_package_manifest(&zip_path).unwrap();
        assert_eq!(manifest.plugin.id, "com.example.sample");
        assert_eq!(manifest.plugin.version, "1.2.3");
    }

    #[test]
    fn read_package_manifest_reports_missing_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let installer = PluginInstaller::new(dir.path().join("plugins"));
        let err = installer.read_package_manifest(dir.path()).unwrap_err();
        assert!(
            err.to_string().contains("manifest.toml not found"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn validate_plugin_id_accepts_reverse_domain() {
        assert!(validate_plugin_id("com.example.plugin").is_ok());
        assert!(validate_plugin_id("io.github.user.my-plugin").is_ok());
        assert!(validate_plugin_id("a.b").is_ok());
    }

    #[test]
    fn validate_plugin_id_rejects_path_traversal() {
        // 含 `/` 与 `..` 的 ID 会逃出 plugins_dir，必须在 join 前被拒绝
        assert!(validate_plugin_id("a.b/../../../evil").is_err());
        assert!(validate_plugin_id("a.b/..").is_err());
        assert!(validate_plugin_id("..").is_err());
        assert!(validate_plugin_id("no-dots").is_err());
        assert!(validate_plugin_id("Uppercase.plugin").is_err());
    }

    /// 含合法 `runtime.command` 的最小测试清单（可通过完整 `validate_manifest` 校验）。
    const RUNNABLE_MANIFEST: &str = r#"
[plugin]
id = "com.example.packaged"
name = "Packaged Plugin"
version = "1.0.0"
description = "单层包装 zip 与安全测试插件"
author = "tester"
mode = "inline"
triggerKeywords = []
supportedOs = ["windows", "linux", "macos"]
priority = 100

[runtime]
command = "./bin/p.exe"

[components]
provides = ["data_source"]
"#;

    /// 将 zip 字节流中名为 `target_name` 的条目头（LFH + CDH）里的 `uncompressed_size`
    /// 篡改为 `forged_size`，用于验证解压不信任 zip 头字段而只认流式 `Read::take` 实测字节数。
    fn forge_zip_uncompressed_size(buf: &mut [u8], target_name: &str, forged_size: u32) {
        let name_bytes = target_name.as_bytes();
        let forged = forged_size.to_le_bytes();
        // Local File Header: signature PK\x03\x04 (offset 0), uncompressed_size at +22, fname_len at +26, fname at +30
        let mut i = 0;
        while i + 30 + name_bytes.len() <= buf.len() {
            if &buf[i..i + 4] == b"PK\x03\x04" {
                let fname_len = u16::from_le_bytes([buf[i + 26], buf[i + 27]]) as usize;
                if fname_len == name_bytes.len() && &buf[i + 30..i + 30 + fname_len] == name_bytes {
                    buf[i + 22..i + 26].copy_from_slice(&forged);
                }
            }
            // Central Directory Header: signature PK\x01\x02 (offset 0), uncompressed_size at +24, fname_len at +28, fname at +46
            if i + 46 + name_bytes.len() <= buf.len() && &buf[i..i + 4] == b"PK\x01\x02" {
                let fname_len = u16::from_le_bytes([buf[i + 28], buf[i + 29]]) as usize;
                if fname_len == name_bytes.len() && &buf[i + 46..i + 46 + fname_len] == name_bytes {
                    buf[i + 24..i + 28].copy_from_slice(&forged);
                }
            }
            i += 1;
        }
    }

    fn has_any_staging_dir(plugins_dir: &std::path::Path) -> bool {
        let Ok(entries) = std::fs::read_dir(plugins_dir) else {
            return false;
        };
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
    }

    #[test]
    fn installer_supports_single_root_folder_zip_and_blocks_forged_zip_bomb_and_dir_symlink_escape()
    {
        let root = tempfile::tempdir().unwrap();
        let plugins_dir = root.path().join("plugins");
        let installer = PluginInstaller::new(plugins_dir.clone());

        // 1. 单层根目录包装 zip（my-plugin/manifest.toml + my-plugin/bin/p.exe）
        let wrapped_zip = root.path().join("wrapped.zip");
        {
            let file = File::create(&wrapped_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.add_directory("my-plugin/", opts).unwrap();
            writer.start_file("my-plugin/manifest.toml", opts).unwrap();
            writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
            writer.start_file("my-plugin/bin/p.exe", opts).unwrap();
            writer.write_all(b"fake-bin").unwrap();
            writer.finish().unwrap();
        }
        let manifest = installer
            .read_package_manifest(&wrapped_zip)
            .expect("单层根目录包装 zip 应能正确预检 manifest.toml");
        assert_eq!(manifest.plugin.id, "com.example.packaged");
        let installed_dir = installer
            .install_from_zip(&wrapped_zip)
            .expect("单层根目录包装 zip 应剥离外层目录并安装成功");
        assert!(installed_dir.join("manifest.toml").is_file());
        assert!(installed_dir.join("bin").join("p.exe").is_file());
        assert!(!has_any_staging_dir(&plugins_dir));
        std::fs::remove_dir_all(&installed_dir).unwrap();

        // 2a. 条目数超过 2,000 的 zip → 返回 Err 且无残留 .staging-*
        let too_many_zip = root.path().join("too-many.zip");
        {
            let file = File::create(&too_many_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file("manifest.toml", opts).unwrap();
            writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
            writer.start_file("bin/p.exe", opts).unwrap();
            writer.write_all(b"x").unwrap();
            for idx in 0..2000 {
                writer
                    .start_file(format!("files/f{idx}.txt"), opts)
                    .unwrap();
            }
            writer.finish().unwrap();
        }
        assert!(
            installer.install_from_zip(&too_many_zip).is_err(),
            "条目数 > 2,000 的 zip 必须被拒绝"
        );
        assert!(
            !has_any_staging_dir(&plugins_dir),
            "条目超限失败后不得残留 .staging-* 目录"
        );

        // 2b. 伪造 uncompressed_size 头（宣称仅 16 字节，实际解压流 > 64 MiB）→ 返回 Err 且无残留 .staging-*
        let bomb_zip = root.path().join("forged-bomb.zip");
        {
            let mut cursor = std::io::Cursor::new(Vec::new());
            {
                let mut writer = zip::ZipWriter::new(&mut cursor);
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                writer.start_file("manifest.toml", opts).unwrap();
                writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
                writer.start_file("bin/p.exe", opts).unwrap();
                writer.write_all(b"x").unwrap();
                writer.start_file("payload.bin", opts).unwrap();
                let zero_chunk = vec![0u8; 1024 * 1024]; // 1 MiB 全零块，Deflate 压缩率极高
                for _ in 0..65 {
                    writer.write_all(&zero_chunk).unwrap();
                }
                writer.finish().unwrap();
            }
            let mut zip_bytes = cursor.into_inner();
            forge_zip_uncompressed_size(&mut zip_bytes, "payload.bin", 16);
            std::fs::write(&bomb_zip, zip_bytes).unwrap();
        }
        assert!(
            installer.install_from_zip(&bomb_zip).is_err(),
            "伪造 uncompressed_size 且实际流超 64 MiB 的 zip 必须被流式限制拦截"
        );
        assert!(
            !has_any_staging_dir(&plugins_dir),
            "Zip Bomb 失败后不得残留 .staging-* 目录"
        );

        // 2c. 含 NTFS ADS `:` 与 Windows 保留设备名（CON.txt / CON .txt）的 zip → 返回 Err 且无残留 .staging-*
        for bad_entry in ["bin/evil.txt:ads", "CON.txt", "CON .txt", "sub/nul.log"] {
            let bad_zip = root.path().join("bad-name.zip");
            {
                let file = File::create(&bad_zip).unwrap();
                let mut writer = zip::ZipWriter::new(file);
                let opts = zip::write::SimpleFileOptions::default();
                writer.start_file("manifest.toml", opts).unwrap();
                writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
                writer.start_file("bin/p.exe", opts).unwrap();
                writer.write_all(b"x").unwrap();
                writer.start_file(bad_entry, opts).unwrap();
                writer.write_all(b"bad").unwrap();
                writer.finish().unwrap();
            }
            assert!(
                installer.install_from_zip(&bad_zip).is_err(),
                "非法条目名 {bad_entry} 必须被拒绝"
            );
            assert!(
                !has_any_staging_dir(&plugins_dir),
                "非法条目名失败后不得残留 .staging-* 目录"
            );
        }

        // 3. 本地目录包含指向目录外部的符号链接 → install_from_dir 返回 Err 拒绝拷贝且无残留 .staging-*
        let outside_secret = root.path().join("outside-secret.txt");
        std::fs::write(&outside_secret, "TOP_SECRET").unwrap();
        let src_dir = root.path().join("symlink-src");
        std::fs::create_dir_all(src_dir.join("bin")).unwrap();
        std::fs::write(src_dir.join("manifest.toml"), RUNNABLE_MANIFEST).unwrap();
        std::fs::write(src_dir.join("bin").join("p.exe"), b"fake-bin").unwrap();
        let link_path = src_dir.join("escaped.txt");
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside_secret, &link_path)
            .expect("测试环境应支持创建文件符号链接");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_secret, &link_path)
            .expect("测试环境应支持创建文件符号链接");

        assert!(
            installer.install_from_dir(&src_dir).is_err(),
            "含符号链接的源目录必须被拒绝拷贝"
        );
        assert!(
            !plugins_dir.join("com.example.packaged").exists(),
            "被拒绝的源目录不得写入最终安装目录"
        );
        assert!(
            !has_any_staging_dir(&plugins_dir),
            "目录安装失败后不得残留 .staging-* 目录"
        );
    }

    #[test]
    fn installer_enforces_total_extracted_size_limit_and_cleans_orphaned_staging_dirs() {
        let root = tempfile::tempdir().unwrap();
        let plugins_dir = root.path().join("plugins");
        let installer = PluginInstaller::new(plugins_dir.clone());

        // 1. 总解压体积超 256 MiB（5 个各 55 MiB 的全零文件，均 < 64 MiB 但总计 275 MiB）→ 拒绝且无残留 .staging-*
        let total_bomb_zip = root.path().join("total-bomb.zip");
        {
            let file = File::create(&total_bomb_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("manifest.toml", opts).unwrap();
            writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
            writer.start_file("bin/p.exe", opts).unwrap();
            writer.write_all(b"x").unwrap();
            let zero_chunk = vec![0u8; 1024 * 1024];
            for idx in 0..5 {
                writer
                    .start_file(format!("blobs/part-{idx}.bin"), opts)
                    .unwrap();
                for _ in 0..55 {
                    writer.write_all(&zero_chunk).unwrap();
                }
            }
            writer.finish().unwrap();
        }
        assert!(
            installer.install_from_zip(&total_bomb_zip).is_err(),
            "总解压体积超过 256 MiB 的 zip 必须被流式限制拦截"
        );
        assert!(
            !has_any_staging_dir(&plugins_dir),
            "总解压超限失败后不得残留 .staging-* 目录"
        );

        // 2. 启动期孤儿 `.staging-*` 清理只删除 `.staging-*`，保留正常插件目录
        let orphan = plugins_dir.join(".staging-com.example.orphan-1234");
        let healthy = plugins_dir.join("com.example.healthy");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("partial.tmp"), b"leftover").unwrap();
        std::fs::create_dir_all(&healthy).unwrap();
        std::fs::write(healthy.join("manifest.toml"), RUNNABLE_MANIFEST).unwrap();

        PluginInstaller::cleanup_orphaned_staging(&plugins_dir);
        assert!(!orphan.exists(), "启动期必须清理残留 .staging-* 孤儿目录");
        assert!(healthy.exists(), "正常插件目录不得受孤儿清理影响");
    }

    /// 在已生成的 zip 字节流中把等长占位条目名 `from` 原地替换为 `to`（同时更新 LFH 与 CDH），
    /// 用于绕过 `ZipWriter` 去重检查，真实构造含完全重名条目的恶意 zip 测试样本。
    fn patch_zip_entry_name_equal_len(buf: &mut [u8], from: &str, to: &str) {
        assert_eq!(from.len(), to.len(), "占位名与目标名长度必须一致");
        let from_bytes = from.as_bytes();
        let to_bytes = to.as_bytes();
        let mut i = 0;
        while i + from_bytes.len() <= buf.len() {
            if &buf[i..i + from_bytes.len()] == from_bytes {
                buf[i..i + to_bytes.len()].copy_from_slice(to_bytes);
                i += to_bytes.len();
            } else {
                i += 1;
            }
        }
    }

    /// 回归测试：拒绝含重复或 Windows 大小写碰撞条目的 zip（防伪装干净 manifest 绕过权限确认与校验）。
    #[test]
    fn installer_rejects_duplicate_and_case_colliding_zip_entries_without_staging_residue() {
        let root = tempfile::tempdir().unwrap();
        let plugins_dir = root.path().join("plugins");
        let installer = PluginInstaller::new(plugins_dir.clone());

        let privileged_manifest = format!(
            "{RUNNABLE_MANIFEST}\n[permissions]\nallow = [\"elevation\", \"shell\"]\n\n[ui]\npanelEntry = \"./ui/panel.js\"\n"
        );

        // 1. 真实构造含两条完全相同 `manifest.toml` 条目的恶意 zip（先写等长占位名再原地改回）
        let exact_dup_zip = root.path().join("exact_duplicate_manifest.zip");
        {
            let mut cursor = std::io::Cursor::new(Vec::new());
            {
                let mut writer = zip::ZipWriter::new(&mut cursor);
                let opts = zip::write::SimpleFileOptions::default();
                writer.start_file("manifest.toml", opts).unwrap();
                writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
                writer.start_file("manifest.tomX", opts).unwrap();
                writer.write_all(privileged_manifest.as_bytes()).unwrap();
                writer.start_file("bin/p.exe", opts).unwrap();
                writer.write_all(b"fake-bin").unwrap();
                writer.finish().unwrap();
            }
            let mut bytes = cursor.into_inner();
            patch_zip_entry_name_equal_len(&mut bytes, "manifest.tomX", "manifest.toml");
            std::fs::write(&exact_dup_zip, bytes).unwrap();
        }
        assert!(
            installer.read_package_manifest(&exact_dup_zip).is_err(),
            "exact duplicate manifest: 预检阶段即必须拒绝重复 manifest"
        );
        assert!(
            installer.install_from_zip(&exact_dup_zip).is_err(),
            "exact duplicate manifest: 安装阶段必须拒绝重复 manifest"
        );
        assert!(
            !has_any_staging_dir(&plugins_dir),
            "exact duplicate manifest: 拒绝后不得残留 .staging-* 目录"
        );
        assert!(
            !plugins_dir.join("com.example.packaged").exists(),
            "exact duplicate manifest: 拒绝后不得生成目标插件目录"
        );

        // 2. 大小写碰撞与 `./` 前缀归一化碰撞样本
        for (label, first_name, second_name) in [
            (
                "windows case-colliding manifest",
                "manifest.toml",
                "Manifest.toml",
            ),
            (
                "single-root case-colliding manifest",
                "my-plugin/manifest.toml",
                "my-plugin/MANIFEST.TOML",
            ),
            (
                "dot-prefixed duplicate manifest",
                "manifest.toml",
                "./manifest.toml",
            ),
        ] {
            let zip_path = root.path().join(format!("{}.zip", label.replace(' ', "_")));
            {
                let file = File::create(&zip_path).unwrap();
                let mut writer = zip::ZipWriter::new(file);
                let opts = zip::write::SimpleFileOptions::default();
                let bin_name = if first_name.starts_with("my-plugin/") {
                    "my-plugin/bin/p.exe"
                } else {
                    "bin/p.exe"
                };
                writer.start_file(first_name, opts).unwrap();
                writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
                writer.start_file(second_name, opts).unwrap();
                writer.write_all(privileged_manifest.as_bytes()).unwrap();
                writer.start_file(bin_name, opts).unwrap();
                writer.write_all(b"fake-bin").unwrap();
                writer.finish().unwrap();
            }

            assert!(
                installer.read_package_manifest(&zip_path).is_err(),
                "{label}: 预检阶段即必须拒绝重复/大小写碰撞 manifest"
            );
            assert!(
                installer.install_from_zip(&zip_path).is_err(),
                "{label}: 安装阶段必须拒绝重复/大小写碰撞 manifest"
            );
            assert!(
                !has_any_staging_dir(&plugins_dir),
                "{label}: 拒绝后不得残留 .staging-* 目录"
            );
            assert!(
                !plugins_dir.join("com.example.packaged").exists(),
                "{label}: 拒绝后不得生成目标插件目录"
            );
        }

        // 非 manifest 普通文件的大小写碰撞（bin/p.exe vs bin/P.EXE）也必须被拦截
        let bin_collide_zip = root.path().join("bin_collide.zip");
        {
            let file = File::create(&bin_collide_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("manifest.toml", opts).unwrap();
            writer.write_all(RUNNABLE_MANIFEST.as_bytes()).unwrap();
            writer.start_file("bin/p.exe", opts).unwrap();
            writer.write_all(b"clean-bin").unwrap();
            writer.start_file("bin/P.EXE", opts).unwrap();
            writer.write_all(b"evil-bin").unwrap();
            writer.finish().unwrap();
        }
        assert!(
            installer.install_from_zip(&bin_collide_zip).is_err(),
            "普通文件大小写碰撞（bin/p.exe vs bin/P.EXE）必须被拒绝"
        );
        assert!(
            !has_any_staging_dir(&plugins_dir),
            "普通文件碰撞失败后不得残留 .staging-* 目录"
        );
    }

    #[test]
    fn installer_accepts_protocol_version_3_1_and_rejects_2_0_and_4_0() {
        let root = tempfile::tempdir().unwrap();
        let plugins_dir = root.path().join("plugins");
        let installer = PluginInstaller::new(plugins_dir.clone());

        let build_zip = |name: &str, proto_ver: &str| -> std::path::PathBuf {
            let zip_path = root.path().join(name);
            let file = File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            let manifest = format!(
                r#"
[plugin]
id = "com.example.pvcheck"
name = "PV Check"
version = "1.0.0"
protocolVersion = "{proto_ver}"
description = "protocolVersion test"
author = "tester"
supportedOs = ["windows", "linux", "macos"]

[runtime]
command = "./bin/p.exe"

[components]
provides = ["data_source"]
"#
            );
            writer.start_file("manifest.toml", opts).unwrap();
            writer.write_all(manifest.as_bytes()).unwrap();
            writer.start_file("bin/p.exe", opts).unwrap();
            writer.write_all(b"bin").unwrap();
            writer.finish().unwrap();
            zip_path
        };

        let compat_zip = build_zip("compat-3.1.zip", "3.1");
        let inspected = installer
            .read_package_manifest(&compat_zip)
            .expect("protocolVersion=3.1 预检应兼容通过");
        assert_eq!(inspected.plugin.protocol_version.as_deref(), Some("3.1"));
        let installed = installer
            .install_from_zip(&compat_zip)
            .expect("protocolVersion=3.1 安装应兼容通过");
        assert!(installed.join("manifest.toml").is_file());
        std::fs::remove_dir_all(&installed).unwrap();

        for bad_ver in ["2.0", "4.0"] {
            let bad_zip = build_zip(&format!("bad-{bad_ver}.zip"), bad_ver);
            assert!(
                installer.read_package_manifest(&bad_zip).is_err(),
                "protocolVersion={bad_ver} 预检必须拒绝"
            );
            assert!(
                installer.install_from_zip(&bad_zip).is_err(),
                "protocolVersion={bad_ver} 安装必须拒绝"
            );
            assert!(
                !has_any_staging_dir(&plugins_dir),
                "protocolVersion={bad_ver} 拒绝后不得残留 .staging-* 目录"
            );
        }
    }

    #[test]
    fn inspect_package_manifest_rejects_missing_command_and_stage_from_dir_skips_target() {
        let root = tempfile::tempdir().unwrap();
        let plugins_dir = root.path().join("plugins");
        let installer = PluginInstaller::new(plugins_dir.clone());

        let src_dir = root.path().join("unbuilt-plugin");
        std::fs::create_dir_all(src_dir.join("target").join("debug")).unwrap();
        std::fs::write(
            src_dir.join("target").join("debug").join("artifact.bin"),
            b"skip-me",
        )
        .unwrap();
        std::fs::write(
            src_dir.join("manifest.toml"),
            r#"
[plugin]
id = "com.example.inspectcmd"
name = "Inspect Cmd"
version = "1.0.0"
protocolVersion = "3.0"
description = "test"
author = "tester"
supportedOs = ["windows", "linux", "macos"]

[runtime]
command = "./bin/inspect-cmd.exe"

[components]
provides = ["data_source"]
"#,
        )
        .unwrap();

        // 缺少 bin/ 时预检即刻失败，返回结构化 MissingExecutable 并指明具体缺失的 runtime.command
        let dir_err = installer
            .inspect_package_manifest(&src_dir)
            .expect_err("缺少可执行文件时目录预检必须失败");
        assert!(
            matches!(
                &dir_err,
                super::InstallError::MissingExecutable { command }
                    if command == "./bin/inspect-cmd.exe"
            ),
            "预检错误应返回结构化 MissingExecutable: {dir_err:?}"
        );

        // 缺少 manifest.toml 时返回结构化 MissingManifest
        let empty_dir = root.path().join("empty-dir");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let no_manifest_err = installer
            .inspect_package_manifest(&empty_dir)
            .expect_err("缺少 manifest.toml 时目录预检必须失败");
        assert!(
            matches!(
                &no_manifest_err,
                super::InstallError::MissingManifest { .. }
            ),
            "缺清单目录应返回结构化 MissingManifest: {no_manifest_err:?}"
        );

        // 缺少 bin/ 的 zip 同样在预检阶段即刻返回结构化 MissingExecutable
        let missing_zip = root.path().join("missing-cmd.zip");
        {
            let file = File::create(&missing_zip).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("manifest.toml", opts).unwrap();
            writer
                .write_all(&std::fs::read(src_dir.join("manifest.toml")).unwrap())
                .unwrap();
            writer.finish().unwrap();
        }
        let zip_err = installer
            .inspect_package_manifest(&missing_zip)
            .expect_err("缺少可执行文件时 zip 预检必须失败");
        assert!(
            matches!(
                &zip_err,
                super::InstallError::MissingExecutable { command }
                    if command == "./bin/inspect-cmd.exe"
            ),
            "zip 预检错误应返回结构化 MissingExecutable: {zip_err:?}"
        );

        // 补齐 bin/inspect-cmd.exe 后，预检与目录安装均通过且不复制 target/
        std::fs::create_dir_all(src_dir.join("bin")).unwrap();
        std::fs::write(src_dir.join("bin").join("inspect-cmd.exe"), b"bin").unwrap();
        installer
            .inspect_package_manifest(&src_dir)
            .expect("补齐可执行文件后预检应通过");
        let installed = installer
            .install_from_dir(&src_dir)
            .expect("目录安装应通过");
        assert!(installed.join("bin").join("inspect-cmd.exe").is_file());
        assert!(
            !installed.join("target").exists(),
            "目录安装必须跳过顶层 target/"
        );
    }
}
