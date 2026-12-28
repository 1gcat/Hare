//! 离线第三方插件开发工具链（`validate` / `pack` / `new`）。
//!
//! 本模块完全在本地离线运行，不连接宿主 `cli_server` HTTP API；
//! 复用 `hare-plugin-protocol` 的 `Manifest` / `validate` / `package`
//! 单一权威规则，并实施与宿主安装器/i18n 加载器同口径的安全与格式校验。

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use hare_plugin_protocol::Manifest;
use hare_plugin_protocol::package::{
    MAX_ICON_BYTES, MAX_MANIFEST_BYTES, MAX_SINGLE_FILE_BYTES, MAX_TOTAL_EXTRACTED_BYTES,
    MAX_ZIP_ENTRIES, find_single_root_prefix, normalize_archive_entry_path, path_to_slash,
    validate_relative_package_path, verify_zip_central_directory,
};
use hare_plugin_protocol::validate::{
    ManifestValidationOptions, validate_manifest_structure,
    validate_plugin_id as protocol_validate_plugin_id,
};
use serde::Serialize;
use serde_json::Value;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// 单个 i18n 语言包文件大小上限（64 KiB，与 `core/i18n` 一致）。
const PLUGIN_CATALOG_MAX_BYTES: u64 = 64 * 1024;
/// i18n 语言包允许的最大嵌套深度（与 `core/i18n` 一致）。
const PLUGIN_CATALOG_MAX_DEPTH: usize = 16;
/// 宿主支持的三语环境代码。
const SUPPORTED_LANGUAGES: &[&str] = &["zh-Hans", "zh-Hant", "en"];
/// 允许的图标文件扩展名。
const ALLOWED_ICON_EXTENSIONS: &[&str] = &["png", "svg", "ico", "jpg", "jpeg", "webp", "gif"];

/// 脚手架模板类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ScaffoldKind {
    /// 行内关键词/触发器插件。
    Inline,
    /// 独立面板 + gpui-shell UI 插件。
    Panel,
    /// 候选项数据源插件。
    Datasource,
}

impl ScaffoldKind {
    /// 返回模板类型的稳定小写名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Panel => "panel",
            Self::Datasource => "datasource",
        }
    }
}

/// 离线插件校验结果摘要。
#[derive(Debug, Clone, Serialize)]
pub struct ValidationReport {
    #[serde(rename = "valid")]
    pub valid: bool,
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    #[serde(rename = "version")]
    pub version: String,
    #[serde(rename = "sourceType")]
    pub source_type: String,
    #[serde(rename = "fileCount")]
    pub file_count: usize,
    #[serde(rename = "warnings")]
    pub warnings: Vec<String>,
}

/// 离线打包选项（控制是否自动调用 Cargo 编译 Rust 插件及目标构建配置）。
///
/// 仅限 `hare-cli` 插件打包入口（`main.rs` 与 `plugin_dev.rs`）使用。
#[derive(Debug, Clone, Copy, Default)]
pub struct PackOptions {
    /// 是否先调用 `cargo build` 编译 `<dir>/Cargo.toml` 并将编译产物直接注入 zip 中 `runtime.command` 声明路径。
    pub build: bool,
    /// 在 `build = true` 时是否采用 debug 构建（默认 `false`，即 `--release`）。
    pub debug: bool,
}

/// 离线打包结果摘要。
#[derive(Debug, Clone, Serialize)]
pub struct PackReport {
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    #[serde(rename = "version")]
    pub version: String,
    #[serde(rename = "outputPath")]
    pub output_path: String,
    #[serde(rename = "fileCount")]
    pub file_count: usize,
}

/// 离线工程脚手架生成结果摘要。
#[derive(Debug, Clone, Serialize)]
pub struct ScaffoldReport {
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    #[serde(rename = "kind")]
    pub kind: String,
    #[serde(rename = "targetDir")]
    pub target_dir: String,
    #[serde(rename = "files")]
    pub files: Vec<String>,
}

/// 归集自目录或 `.zip` 的安全校验工作快照（避免在校验前整包解压到磁盘）。
struct PackageContent {
    /// 规范化相对路径（`/` 分隔） → 文件实测字节数。
    file_sizes: BTreeMap<String, u64>,
    /// `manifest.toml` 原始字节。
    manifest_bytes: Vec<u8>,
    /// 可选 `gpui-shell.json` 原始字节。
    shell_manifest_bytes: Option<Vec<u8>>,
    /// `i18n/<lang>.json` 相对路径 → 原始字节。
    i18n_files: BTreeMap<String, Vec<u8>>,
    /// 目录校验模式下，若某个目录路径被引用为常规文件（如 `command`），记录冲突集合。
    dir_paths: HashSet<String>,
}

/// 离线校验插件目录或 `.zip` 安装包。
///
/// 参数：`path` - 插件源码目录或 `.zip` 包路径。
/// 返回：校验摘要 `ValidationReport`；任一规范或安全检查失败返回错误。
pub fn validate_package(path: &Path) -> Result<ValidationReport> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("无法访问插件路径: {}", path.display()))?;
    if meta.file_type().is_symlink() {
        anyhow::bail!("源路径不能是符号链接: {}", path.display());
    }

    let (source_type, content, require_command) = if meta.is_dir() {
        ("directory", collect_directory_content(path, false)?, false)
    } else if meta.is_file()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        ("zip", collect_zip_content(path)?, true)
    } else {
        anyhow::bail!("不支持的插件格式，请提供插件目录或 .zip 文件");
    };

    let (manifest, warnings) = validate_package_content(&content, require_command, false)?;

    Ok(ValidationReport {
        valid: true,
        plugin_id: manifest.plugin.id,
        version: manifest.plugin.version,
        source_type: source_type.to_string(),
        file_count: content.file_sizes.len(),
        warnings,
    })
}

/// 离线校验并打包插件目录为标准 `.zip` 安装包（`manifest.toml` 位于包根，不自动触发构建）。
///
/// 参数：`dir` - 插件目录；`out` - 可选输出 `.zip` 路径。
/// 返回：打包摘要 `PackReport`；校验或写入失败返回错误。
#[cfg(test)]
pub fn pack_package(dir: &Path, out: Option<&Path>) -> Result<PackReport> {
    pack_package_with_options(dir, out, PackOptions::default())
}

/// 离线校验并打包插件目录为标准 `.zip` 安装包，支持通过 `options.build` 自动编译 Cargo Rust 插件并注入可执行产物。
///
/// 参数：`dir` - 插件目录；`out` - 可选输出 `.zip` 路径；`options` - 构建与打包选项。
/// 返回：打包摘要 `PackReport`；构建、校验或写入失败返回错误。
pub fn pack_package_with_options(
    dir: &Path,
    out: Option<&Path>,
    options: PackOptions,
) -> Result<PackReport> {
    let dir_meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("无法访问插件目录: {}", dir.display()))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        anyhow::bail!(
            "pack 目标必须是真实目录（不支持符号链接或文件）: {}",
            dir.display()
        );
    }

    if let Some(p) = out {
        if p.is_dir() {
            anyhow::bail!(
                "输出路径不能是已存在的目录，请指定 .zip 文件路径: {}",
                p.display()
            );
        }
        if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) {
            anyhow::bail!("输出路径必须以 .zip 结尾: {}", p.display());
        }
    }

    let mut content = collect_directory_content(dir, options.build)?;
    let injected_binary = if options.build {
        // 先校验 manifest 结构（暂不强制要求可执行文件已在源目录中），避免清单非法时浪费编译时间。
        let (prelim_manifest, _warnings) = validate_package_content(&content, false, false)?;
        let (zip_rel_path, built_abs_path, built_size) =
            build_cargo_plugin_binary(dir, &prelim_manifest.runtime.command, options.debug)?;
        if content.dir_paths.contains(&zip_rel_path) {
            anyhow::bail!(
                "runtime.command '{}' 指向目录而非常规文件",
                prelim_manifest.runtime.command
            );
        }
        content
            .file_sizes
            .retain(|existing, _| !existing.eq_ignore_ascii_case(&zip_rel_path));
        content.file_sizes.insert(zip_rel_path.clone(), built_size);
        let total_size: u64 = content.file_sizes.values().copied().sum();
        if total_size > MAX_TOTAL_EXTRACTED_BYTES {
            anyhow::bail!(
                "插件总体积超过 {} MiB 上限",
                MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
            );
        }
        Some((zip_rel_path, built_abs_path))
    } else {
        None
    };

    let has_cargo_manifest = dir.join("Cargo.toml").is_file();
    let (manifest, _warnings) = validate_package_content(&content, true, has_cargo_manifest)?;
    let plugin_id = manifest.plugin.id;
    let version = manifest.plugin.version;
    let cmd_rel = normalize_manifest_rel_path(&manifest.runtime.command)
        .map_err(|e| anyhow::anyhow!("runtime.command 非法: {e}"))?;
    let default_name = format!("{plugin_id}-{version}.zip");
    let out_path = match out {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?.join(default_name),
    };

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建输出目录失败: {}", parent.display()))?;
    }

    let canonical_dir = dir.canonicalize()?;
    let out_parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_out_parent = out_parent.canonicalize()?;
    let out_file_name = out_path.file_name().context("输出路径缺少文件名")?;
    if canonical_out_parent.starts_with(&canonical_dir) {
        anyhow::bail!(
            "输出 .zip 文件不能放在被打包目录内部: {}",
            out_path.display()
        );
    }

    let mut files = collect_pack_files(dir, options.build)?;
    let injected_key = if let Some((zip_rel, abs_path)) = injected_binary {
        // 移除同路径或仅大小写不同的旧产物条目，确保新编译产物唯一且不会触发大小写碰撞。
        files.retain(|existing, _| !existing.eq_ignore_ascii_case(&zip_rel));
        files.insert(zip_rel.clone(), abs_path);
        Some(zip_rel)
    } else {
        None
    };
    let file_count = files.len();

    // 写入同目录临时文件后再原子落盘，避免中途失败留下残缺 zip
    let mut temp_file =
        tempfile::NamedTempFile::new_in(&canonical_out_parent).context("创建临时 zip 文件失败")?;
    {
        let mut writer = ZipWriter::new(temp_file.as_file_mut());
        let base_options =
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (rel_slash, abs_path) in &files {
            let entry_options = entry_zip_options(
                base_options,
                rel_slash,
                abs_path,
                &cmd_rel,
                injected_key.as_deref(),
            );
            writer
                .start_file(rel_slash, entry_options)
                .with_context(|| format!("写入 zip 条目失败: {rel_slash}"))?;
            let mut src = std::fs::File::open(abs_path)
                .with_context(|| format!("读取文件失败: {}", abs_path.display()))?;
            let written = copy_bounded(&mut src, &mut writer, MAX_SINGLE_FILE_BYTES)
                .with_context(|| format!("写入 zip 文件超限或失败: {rel_slash}"))?;
            let _ = written;
        }
        writer.finish().context("完成 zip 归档写入失败")?;
    }

    let final_out = canonical_out_parent.join(out_file_name);
    if final_out.exists() {
        std::fs::remove_file(&final_out)
            .with_context(|| format!("覆盖已有输出文件失败: {}", final_out.display()))?;
    }
    temp_file
        .persist(&final_out)
        .map_err(|e| anyhow::anyhow!("落盘输出 zip 失败: {}", e.error))?;

    // 二次验证产出的 zip 包满足全部安装校验规范
    let _ = validate_package(&final_out)?;

    Ok(PackReport {
        plugin_id,
        version,
        output_path: display_path(&final_out),
        file_count,
    })
}

/// 调用 `cargo build` 编译 Rust 插件工程并定位与 `runtime.command` 对应的可执行产物。
///
/// 参数：`dir` - 含 `Cargo.toml` 的插件源码根目录；`raw_command` - 清单中声明的 `runtime.command`；
///       `debug` - 为 `true` 时构建 debug profile，否则构建 `--release`。
/// 返回：`(zip 内规范相对路径, 磁盘编译产物绝对路径, 实测字节数)`；缺少 `Cargo.toml`、编译失败或找不到目标二进制时返回错误。
fn build_cargo_plugin_binary(
    dir: &Path,
    raw_command: &str,
    debug: bool,
) -> Result<(String, PathBuf, u64)> {
    let cargo_toml = dir.join("Cargo.toml");
    let cargo_meta = std::fs::symlink_metadata(&cargo_toml).with_context(|| {
        format!(
            "使用 --build 需要插件根目录存在 Cargo.toml: {}",
            dir.display()
        )
    })?;
    if cargo_meta.file_type().is_symlink() || !cargo_meta.is_file() {
        anyhow::bail!(
            "插件根目录的 Cargo.toml 必须是常规文件: {}",
            cargo_toml.display()
        );
    }

    let cmd_rel = normalize_manifest_rel_path(raw_command)
        .map_err(|e| anyhow::anyhow!("runtime.command 非法: {e}"))?;
    let cmd_file_name = Path::new(&cmd_rel)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .context("无法从 runtime.command 解析可执行文件名")?;

    let mut cmd = Command::new("cargo");
    cmd.arg("build").arg("--manifest-path").arg(&cargo_toml);
    if !debug {
        cmd.arg("--release");
    }
    // 禁止子进程向 stdout 写入干扰信息，确保 `hare --json plugins pack --build` 输出纯净 JSON。
    cmd.stdout(Stdio::null()).stderr(Stdio::inherit());

    let status = cmd
        .status()
        .context("调用 cargo build 失败，请确认已安装 Rust 工具链并可在 PATH 中访问 cargo")?;
    if !status.success() {
        anyhow::bail!("cargo build 编译插件失败（退出码: {status}）");
    }

    let profile_dir = dir
        .join("target")
        .join(if debug { "debug" } else { "release" });
    let (zip_rel, built_path) = resolve_cargo_built_binary(&profile_dir, &cmd_rel, cmd_file_name)?;
    let bin_meta = std::fs::symlink_metadata(&built_path)
        .with_context(|| format!("读取编译产物信息失败: {}", built_path.display()))?;
    if bin_meta.file_type().is_symlink() || !bin_meta.is_file() {
        anyhow::bail!("编译产物必须是常规文件: {}", built_path.display());
    }
    let size = bin_meta.len();
    if size > MAX_SINGLE_FILE_BYTES {
        anyhow::bail!(
            "编译产物 '{}' 大小 {} 字节超过单文件 {} MiB 上限",
            built_path.display(),
            size,
            MAX_SINGLE_FILE_BYTES / (1024 * 1024)
        );
    }

    Ok((zip_rel, built_path, size))
}

/// 在 Cargo 输出目录（`target/release` 或 `target/debug`）中定位与 `runtime.command` 匹配的二进制文件。
///
/// 在 Windows 上支持无扩展名 `runtime.command` 回退匹配 `<name>.exe`，在非 Windows 上支持 `.exe` 清单回退匹配无扩展名产物。
/// 参数：`profile_dir` - Cargo profile 输出目录；`cmd_rel` - 规范化的 `runtime.command` 相对路径；`cmd_file_name` - 目标文件名。
/// 返回：`(写入 zip 的规范相对路径, 实际编译产物路径)`；未找到匹配产物时返回错误。
fn resolve_cargo_built_binary(
    profile_dir: &Path,
    cmd_rel: &str,
    cmd_file_name: &str,
) -> Result<(String, PathBuf)> {
    let direct = profile_dir.join(cmd_file_name);
    if direct.is_file() {
        return Ok((cmd_rel.to_string(), direct));
    }

    #[cfg(windows)]
    if !cmd_file_name.to_ascii_lowercase().ends_with(".exe") {
        let with_exe = profile_dir.join(format!("{cmd_file_name}.exe"));
        if with_exe.is_file() {
            return Ok((format!("{cmd_rel}.exe"), with_exe));
        }
    }

    #[cfg(not(windows))]
    if let Some(stem) = cmd_file_name
        .strip_suffix(".exe")
        .or_else(|| cmd_file_name.strip_suffix(".EXE"))
    {
        let without_exe = profile_dir.join(stem);
        if without_exe.is_file() {
            return Ok((cmd_rel.to_string(), without_exe));
        }
    }

    anyhow::bail!(
        "cargo build 已完成，但在 {} 中未找到与 runtime.command ('{}') 匹配的二进制文件 '{}'，请核对 Cargo.toml 的 bin 名称",
        profile_dir.display(),
        cmd_rel,
        cmd_file_name
    )
}

/// 默认插件 SDK Git 仓库地址（`hare-plugin-api` / `hare-plugin-sdk-rust` 未发布 crates.io 时的默认来源）。
const DEFAULT_SDK_GIT_REPO: &str = "https://github.com/1gcat/Hare";

/// 生成符合 3.0 协议与 `PluginApp::builder()` 规范的离线插件脚手架工程。
///
/// 参数：`name` - 插件名或目标路径；`kind` - 模板类型；`base_dir` - 相对路径基准目录；
///       `sdk_path` - 可选本地 Hare 仓库根目录或 `crates/` 目录，传入时生成 `path` 依赖以便离线构建。
/// 返回：生成结果 `ScaffoldReport`；名称非法、目标已存在或 `sdk_path` 无效时返回错误。
pub fn scaffold_new(
    name: &str,
    kind: ScaffoldKind,
    base_dir: &Path,
    sdk_path: Option<&Path>,
) -> Result<ScaffoldReport> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("插件名称不能为空");
    }

    let raw_target = Path::new(trimmed);
    let target_dir = if raw_target.is_absolute() {
        raw_target.to_path_buf()
    } else {
        base_dir.join(raw_target)
    };
    if target_dir.exists() {
        anyhow::bail!("目标目录已存在: {}", target_dir.display());
    }

    let dir_name = raw_target
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("无法从参数解析有效的插件目录名")?;
    validate_relative_package_path(dir_name).map_err(anyhow::Error::msg)?;

    let slug = sanitize_plugin_slug(dir_name);
    let plugin_id = format!("com.example.{slug}");
    protocol_validate_plugin_id(&plugin_id).map_err(anyhow::Error::msg)?;

    let sdk_dirs = sdk_path.map(resolve_sdk_crate_dirs).transpose()?;
    let display_name = humanize_slug(&slug);
    let manifest_toml = render_scaffold_manifest(&plugin_id, &slug, &display_name, kind);
    let cargo_toml = render_scaffold_cargo(&slug, sdk_dirs.as_ref())?;
    let main_rs = render_scaffold_main(&plugin_id, &display_name, kind);
    let zh_hans_json = serde_json::to_string_pretty(&serde_json::json!({
        "title": display_name,
        "greeting": format!("来自 {display_name} 的问候")
    }))?;
    let en_json = serde_json::to_string_pretty(&serde_json::json!({
        "title": display_name,
        "greeting": format!("Hello from {display_name}")
    }))?;

    std::fs::create_dir_all(target_dir.join("src"))?;
    std::fs::create_dir_all(target_dir.join("i18n"))?;

    let mut created_files = vec![
        "Cargo.toml".to_string(),
        "manifest.toml".to_string(),
        "src/main.rs".to_string(),
        "i18n/zh-Hans.json".to_string(),
        "i18n/en.json".to_string(),
    ];

    std::fs::write(target_dir.join("Cargo.toml"), cargo_toml)?;
    std::fs::write(target_dir.join("manifest.toml"), manifest_toml)?;
    std::fs::write(target_dir.join("src").join("main.rs"), main_rs)?;
    std::fs::write(target_dir.join("i18n").join("zh-Hans.json"), zh_hans_json)?;
    std::fs::write(target_dir.join("i18n").join("en.json"), en_json)?;

    if kind == ScaffoldKind::Panel {
        std::fs::create_dir_all(target_dir.join("ui"))?;
        let panel_js = render_scaffold_panel_js(&display_name);
        std::fs::write(target_dir.join("ui").join("panel.js"), panel_js)?;
        created_files.push("ui/panel.js".to_string());
    }

    Ok(ScaffoldReport {
        plugin_id,
        kind: kind.as_str().to_string(),
        target_dir: target_dir.to_string_lossy().to_string(),
        files: created_files,
    })
}

/// 扫描本地目录收集文件清点与校验所需关键载荷（不跟随符号链接）。
/// 参数：`dir` - 插件目录；`exclude_cargo_sources` - 是否同时跳过顶层 Rust 源码/清单文件（`--build` 打包模式使用）。
fn collect_directory_content(dir: &Path, exclude_cargo_sources: bool) -> Result<PackageContent> {
    let canonical_root = dir
        .canonicalize()
        .with_context(|| format!("规范化插件目录失败: {}", dir.display()))?;

    let mut file_sizes = BTreeMap::new();
    let mut dir_paths = HashSet::new();
    let mut seen_keys = HashSet::new();
    let mut total_bytes: u64 = 0;
    let mut entry_count: usize = 0;
    let mut manifest_bytes = None;
    let mut shell_manifest_bytes = None;
    let mut i18n_files = BTreeMap::new();

    let walker = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !is_ignored_source_dir_entry(entry, dir, exclude_cargo_sources));

    for entry in walker {
        let entry = entry.map_err(|e| anyhow::anyhow!("遍历插件目录失败: {e}"))?;
        if entry.file_type().is_symlink() {
            anyhow::bail!("插件目录内不允许存在符号链接: {}", entry.path().display());
        }

        let canonical_entry = entry
            .path()
            .canonicalize()
            .with_context(|| format!("规范化路径失败: {}", entry.path().display()))?;
        if !canonical_entry.starts_with(&canonical_root) {
            anyhow::bail!("检测到路径逃逸: {}", entry.path().display());
        }

        let rel = entry
            .path()
            .strip_prefix(dir)
            .map_err(|e| anyhow::anyhow!("剥离目录前缀失败: {e}"))?;
        if rel.as_os_str().is_empty() {
            continue;
        }

        entry_count = entry_count.saturating_add(1);
        if entry_count > MAX_ZIP_ENTRIES {
            anyhow::bail!("插件目录条目数超过上限 ({MAX_ZIP_ENTRIES})");
        }

        let rel_str = rel.to_string_lossy();
        let safe_rel = validate_relative_package_path(&rel_str).map_err(anyhow::Error::msg)?;
        let slash_rel = path_to_slash(&safe_rel);
        let canonical_key = slash_rel.to_ascii_lowercase();
        if !seen_keys.insert(canonical_key) {
            anyhow::bail!("目录内存在重复或仅大小写不同的路径碰撞: {slash_rel}");
        }

        if entry.file_type().is_dir() {
            dir_paths.insert(slash_rel);
            continue;
        }
        if !entry.file_type().is_file() {
            anyhow::bail!("不支持的特殊文件类型: {}", entry.path().display());
        }

        let remaining_total = MAX_TOTAL_EXTRACTED_BYTES.saturating_sub(total_bytes);
        let file_limit = MAX_SINGLE_FILE_BYTES.min(remaining_total);
        let mut f = std::fs::File::open(entry.path())?;
        let actual_size = if slash_rel.eq_ignore_ascii_case("manifest.toml") {
            let bytes = read_bounded_vec(&mut f, MAX_MANIFEST_BYTES, "manifest.toml")?;
            let len = bytes.len() as u64;
            if len > file_limit {
                anyhow::bail!(
                    "插件总体积超过 {} MiB 上限",
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                );
            }
            manifest_bytes = Some(bytes);
            len
        } else if slash_rel.eq_ignore_ascii_case("gpui-shell.json") {
            let bytes = read_bounded_vec(&mut f, MAX_MANIFEST_BYTES, "gpui-shell.json")?;
            let len = bytes.len() as u64;
            if len > file_limit {
                anyhow::bail!(
                    "插件总体积超过 {} MiB 上限",
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                );
            }
            shell_manifest_bytes = Some(bytes);
            len
        } else if is_i18n_entry(&slash_rel) {
            let bytes = read_bounded_vec(&mut f, PLUGIN_CATALOG_MAX_BYTES, &slash_rel)?;
            let len = bytes.len() as u64;
            if len > file_limit {
                anyhow::bail!(
                    "插件总体积超过 {} MiB 上限",
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                );
            }
            i18n_files.insert(slash_rel.clone(), bytes);
            len
        } else {
            copy_bounded(&mut f, &mut std::io::sink(), file_limit).with_context(|| {
                format!(
                    "文件 '{}' 超过体积限制（单文件 <= {} MiB，全包 <= {} MiB）",
                    slash_rel,
                    MAX_SINGLE_FILE_BYTES / (1024 * 1024),
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                )
            })?
        };
        total_bytes = total_bytes.saturating_add(actual_size);
        file_sizes.insert(slash_rel, actual_size);
    }

    let manifest_bytes = manifest_bytes.context("插件目录根目录缺少 manifest.toml")?;
    Ok(PackageContent {
        file_sizes,
        manifest_bytes,
        shell_manifest_bytes,
        i18n_files,
        dir_paths,
    })
}

/// 流式扫描 `.zip` 归档收集安全校验快照（含中央目录重复校验、符号链接拦截与 Zip Bomb 防护）。
fn collect_zip_content(zip_path: &Path) -> Result<PackageContent> {
    let file = std::fs::File::open(zip_path)
        .with_context(|| format!("打开 zip 文件失败: {}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("解析 zip 归档失败: {}", zip_path.display()))?;

    if archive.len() > MAX_ZIP_ENTRIES {
        anyhow::bail!("zip 条目数 {} 超过上限 {}", archive.len(), MAX_ZIP_ENTRIES);
    }
    let mut cd_file = std::fs::File::open(zip_path)
        .with_context(|| format!("打开 zip 中央目录失败: {}", zip_path.display()))?;
    verify_zip_central_directory(
        &mut cd_file,
        archive.central_directory_start(),
        archive.len(),
    )
    .map_err(anyhow::Error::msg)?;

    let mut raw_names = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let raw_name = entry.name()?.into_owned();
        if raw_name.chars().any(|c| c.is_control()) {
            anyhow::bail!("zip 条目名包含控制字符: {raw_name}");
        }
        raw_names.push(raw_name);
    }

    let common_prefix = find_single_root_prefix(&raw_names);
    let mut seen_keys = HashSet::with_capacity(raw_names.len());
    let mut file_sizes = BTreeMap::new();
    let mut dir_paths = HashSet::new();
    let mut total_extracted: u64 = 0;
    let mut manifest_bytes = None;
    let mut shell_manifest_bytes = None;
    let mut i18n_files = BTreeMap::new();

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let raw_name = entry.name()?.into_owned();

        if is_zip_entry_symlink(&entry) {
            anyhow::bail!("zip 内不允许包含符号链接: {raw_name}");
        }

        let Some((rel_path, canonical_key)) =
            normalize_archive_entry_path(&raw_name, common_prefix.as_deref())
                .map_err(anyhow::Error::msg)?
        else {
            continue;
        };

        if !seen_keys.insert(canonical_key) {
            anyhow::bail!("zip 内存在重复或大小写碰撞条目: {raw_name}");
        }

        let slash_rel = path_to_slash(&rel_path);
        if entry.is_dir() {
            dir_paths.insert(slash_rel);
            continue;
        }

        let remaining_total = MAX_TOTAL_EXTRACTED_BYTES.saturating_sub(total_extracted);
        let file_limit = MAX_SINGLE_FILE_BYTES.min(remaining_total);

        let actual_size = if slash_rel.eq_ignore_ascii_case("manifest.toml") {
            let bytes = read_bounded_vec(&mut entry, MAX_MANIFEST_BYTES, "manifest.toml")?;
            let len = bytes.len() as u64;
            if len > file_limit {
                anyhow::bail!(
                    "zip 总解压体积超过 {} MiB 上限",
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                );
            }
            if manifest_bytes.is_some() {
                anyhow::bail!("zip 中存在多个 manifest.toml");
            }
            manifest_bytes = Some(bytes);
            len
        } else if slash_rel.eq_ignore_ascii_case("gpui-shell.json") {
            let bytes = read_bounded_vec(&mut entry, MAX_MANIFEST_BYTES, "gpui-shell.json")?;
            let len = bytes.len() as u64;
            if len > file_limit {
                anyhow::bail!(
                    "zip 总解压体积超过 {} MiB 上限",
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                );
            }
            shell_manifest_bytes = Some(bytes);
            len
        } else if is_i18n_entry(&slash_rel) {
            let bytes = read_bounded_vec(&mut entry, PLUGIN_CATALOG_MAX_BYTES, &slash_rel)?;
            let len = bytes.len() as u64;
            if len > file_limit {
                anyhow::bail!(
                    "zip 总解压体积超过 {} MiB 上限",
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                );
            }
            i18n_files.insert(slash_rel.clone(), bytes);
            len
        } else {
            copy_bounded(&mut entry, &mut std::io::sink(), file_limit).with_context(|| {
                format!(
                    "zip 条目 '{}' 超出解压大小限制（单文件 <= {} MiB，全包 <= {} MiB）",
                    raw_name,
                    MAX_SINGLE_FILE_BYTES / (1024 * 1024),
                    MAX_TOTAL_EXTRACTED_BYTES / (1024 * 1024)
                )
            })?
        };

        total_extracted = total_extracted.saturating_add(actual_size);
        file_sizes.insert(slash_rel, actual_size);
    }

    let manifest_bytes = manifest_bytes.context("zip 包中未找到 manifest.toml")?;
    Ok(PackageContent {
        file_sizes,
        manifest_bytes,
        shell_manifest_bytes,
        i18n_files,
        dir_paths,
    })
}

/// 校验已收集的插件包内容（目录与 zip 共享）。
///
/// 参数：`content` - 已收集的包内文件视图；`require_command` - 是否强制要求 `runtime.command` 实际存在于包内
/// （开发目录 `validate` 设为 `false` 仅告警；`pack` 与 `.zip` 校验设为 `true` 阻断不可安装包）；
/// `suggest_cargo_build` - 缺失可执行文件且存在 `Cargo.toml` 时是否在错误中建议 `--build`。
/// 返回：解析后的 `(Manifest, warnings)`；存在结构或安全错误时返回 `Err`。
fn validate_package_content(
    content: &PackageContent,
    require_command: bool,
    suggest_cargo_build: bool,
) -> Result<(Manifest, Vec<String>)> {
    let manifest_text = String::from_utf8(content.manifest_bytes.clone())
        .context("manifest.toml 不是合法 UTF-8 编码")?;

    let manifest: Manifest =
        toml::from_str(&manifest_text).context("manifest.toml 反序列化失败")?;

    let report = validate_manifest_structure(
        &manifest,
        ManifestValidationOptions {
            require_current_os: false,
        },
    );
    if !report.errors.is_empty() {
        anyhow::bail!("{}", report.errors.join("; "));
    }
    let mut warnings = report.warnings;

    // 1. runtime.command 在包内的实际文件状态检查
    let cmd_rel = normalize_manifest_rel_path(&manifest.runtime.command)
        .map_err(|e| anyhow::anyhow!("runtime.command 非法: {e}"))?;
    if content.dir_paths.contains(&cmd_rel) {
        anyhow::bail!(
            "runtime.command '{}' 指向目录而非常规文件",
            manifest.runtime.command
        );
    }
    let has_command = content.file_sizes.contains_key(&cmd_rel)
        || (!cmd_rel.to_ascii_lowercase().ends_with(".exe")
            && content.file_sizes.contains_key(&format!("{cmd_rel}.exe")));
    if !has_command {
        if require_command {
            if suggest_cargo_build {
                anyhow::bail!(
                    "未在插件包内找到 runtime.command 可执行文件 '{}'。检测到 Cargo.toml，可使用 'hare plugins pack <目录> --build' 自动编译并打包，或先编译并将产物放入该路径",
                    manifest.runtime.command
                );
            }
            anyhow::bail!(
                "未在插件包内找到 runtime.command 可执行文件 '{}'，请先编译并将可执行产物放入该路径后再打包/安装",
                manifest.runtime.command
            );
        }
        warnings.push(format!(
            "未在包内发现 runtime.command 可执行文件 '{}'（未编译源码工程可忽略，分发前需构建放入）",
            manifest.runtime.command
        ));
    }

    // 2. [ui] 入口与可选 gpui-shell.json 校验
    if let Some(ui) = &manifest.ui {
        for (field, entry_opt) in [
            ("ui.panelEntry", &ui.panel_entry),
            ("ui.settingsEntry", &ui.settings_entry),
        ] {
            if let Some(raw_entry) = entry_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let norm = normalize_manifest_rel_path(raw_entry)
                    .map_err(|e| anyhow::anyhow!("{field} 非法: {e}"))?;
                if content.dir_paths.contains(&norm) || !content.file_sizes.contains_key(&norm) {
                    anyhow::bail!("{field} 指向的文件不存在于插件包内: {raw_entry}");
                }
            }
        }
    }
    if let Some(shell_bytes) = &content.shell_manifest_bytes {
        validate_shell_manifest_bytes(shell_bytes)?;
    }

    // 3. [icon] 路径、体积与扩展名校验
    if let Some(icon) = &manifest.icon {
        let norm_icon = normalize_manifest_rel_path(&icon.path)
            .map_err(|e| anyhow::anyhow!("icon.path 非法: {e}"))?;
        if content.dir_paths.contains(&norm_icon) {
            anyhow::bail!("icon.path 指向目录而非常规文件: {}", icon.path);
        }
        let icon_size = content
            .file_sizes
            .get(&norm_icon)
            .with_context(|| format!("icon.path 指向的图标文件不存在: {}", icon.path))?;
        if *icon_size > MAX_ICON_BYTES {
            anyhow::bail!(
                "图标文件 '{}' 大小 {} 字节超过 {} MiB 上限",
                icon.path,
                icon_size,
                MAX_ICON_BYTES / (1024 * 1024)
            );
        }
        let ext_ok = Path::new(&norm_icon)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                ALLOWED_ICON_EXTENSIONS
                    .iter()
                    .any(|allowed| e.eq_ignore_ascii_case(allowed))
            });
        if !ext_ok {
            anyhow::bail!(
                "icon.path '{}' 扩展名不支持（允许: {}）",
                icon.path,
                ALLOWED_ICON_EXTENSIONS.join(", ")
            );
        }
    }

    // 4. i18n/*.json 语言包格式、深度与编码校验
    for (rel_path, bytes) in &content.i18n_files {
        let path_obj = Path::new(rel_path);
        if !path_obj
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            anyhow::bail!("i18n 目录内仅允许 .json 语言包文件: {rel_path}");
        }
        if let Some(stem) = path_obj.file_stem().and_then(|s| s.to_str())
            && !SUPPORTED_LANGUAGES.contains(&stem)
        {
            warnings.push(format!(
                "i18n 文件 '{}' 的语言标识 '{}' 不在内置支持列表 {:?} 中",
                rel_path, stem, SUPPORTED_LANGUAGES
            ));
        }
        validate_i18n_json_bytes(rel_path, bytes)?;
    }

    Ok((manifest, warnings))
}

/// 校验 `gpui-shell.json` 必须为 JSON 对象且不得声明外部 `dependencies`。
fn validate_shell_manifest_bytes(bytes: &[u8]) -> Result<()> {
    let parsed: Value = serde_json::from_slice(bytes).context("gpui-shell.json 不是合法 JSON")?;
    let Some(obj) = parsed.as_object() else {
        anyhow::bail!("gpui-shell.json 顶层必须是 JSON 对象");
    };
    if let Some(deps) = obj.get("dependencies") {
        let non_empty = match deps {
            Value::Object(map) => !map.is_empty(),
            Value::Null => false,
            _ => true,
        };
        if non_empty {
            anyhow::bail!("安全限制：gpui-shell.json 禁止声明非空 dependencies");
        }
    }
    Ok(())
}

/// 校验单个 `i18n/*.json` 语言包（仅允许对象与字符串叶子，嵌套深度 `<= 16`）。
fn validate_i18n_json_bytes(rel_path: &str, bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 > PLUGIN_CATALOG_MAX_BYTES {
        anyhow::bail!(
            "i18n 文件 '{rel_path}' 超过 {} 字节上限",
            PLUGIN_CATALOG_MAX_BYTES
        );
    }
    let parsed: Value =
        serde_json::from_slice(bytes).with_context(|| format!("解析 {rel_path} 失败"))?;
    if !matches!(parsed, Value::Object(_)) || !validate_plugin_catalog_value(&parsed) {
        anyhow::bail!("i18n 文件 '{rel_path}' 顶层必须是对象且叶子节点仅允许字符串");
    }
    check_dotted_depth(&parsed, PLUGIN_CATALOG_MAX_DEPTH, rel_path)?;
    Ok(())
}

/// 迭代检查 JSON 语言包所有节点仅由对象和字符串叶子组成。
fn validate_plugin_catalog_value(value: &Value) -> bool {
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        match node {
            Value::Object(map) => {
                for v in map.values() {
                    stack.push(v);
                }
            }
            Value::String(_) => {}
            _ => return false,
        }
    }
    true
}

/// 检查扁平 dotted 键与嵌套层级总深度是否超过 `max_depth`。
fn check_dotted_depth(value: &Value, max_depth: usize, rel_path: &str) -> Result<()> {
    let Value::Object(root_map) = value else {
        return Ok(());
    };
    let mut stack: Vec<(usize, &str, &Value)> = root_map
        .iter()
        .map(|(k, v)| (0usize, k.as_str(), v))
        .collect();
    while let Some((prefix_depth, key, val)) = stack.pop() {
        let segs = key.bytes().filter(|&b| b == b'.').count() + 1;
        let depth = prefix_depth.saturating_add(segs);
        if depth > max_depth {
            anyhow::bail!(
                "i18n 文件 '{rel_path}' 键 '{key}' 嵌套深度 {depth} 超过上限 {max_depth}"
            );
        }
        if let Value::Object(sub) = val {
            for (sub_k, sub_v) in sub {
                stack.push((depth, sub_k.as_str(), sub_v));
            }
        }
    }
    Ok(())
}

/// 判断目录遍历条目是否为应忽略的源码工程顶层目录或 Cargo 源码文件。
///
/// 始终跳过顶层非符号链接目录 `target` 与 `.git`；在 `exclude_cargo_sources = true`（`--build` 打包模式）时，
/// 额外跳过顶层 Rust 源码与工程文件（`src/`、`tests/`、`benches/`、`Cargo.toml`、`Cargo.lock`），保证分发包纯净。
fn is_ignored_source_dir_entry(
    entry: &walkdir::DirEntry,
    root: &Path,
    exclude_cargo_sources: bool,
) -> bool {
    if entry.file_type().is_symlink() {
        return false;
    }
    let Ok(rel) = entry.path().strip_prefix(root) else {
        return false;
    };
    let mut comps = rel.components();
    let Some(std::path::Component::Normal(first)) = comps.next() else {
        return false;
    };
    if comps.next().is_some() {
        return false;
    }
    let name = first.to_string_lossy();
    if entry.file_type().is_dir() {
        if name == "target" || name == ".git" {
            return true;
        }
        return exclude_cargo_sources && matches!(name.as_ref(), "src" | "tests" | "benches");
    }
    exclude_cargo_sources
        && entry.file_type().is_file()
        && matches!(name.as_ref(), "Cargo.toml" | "Cargo.lock")
}

/// 收集打包所需的全部常规文件（保持有序且以 `/` 相对路径表示，`manifest.toml` 在根）。
/// 参数：`dir` - 插件目录；`exclude_cargo_sources` - 是否排除顶层 Rust 源码与 Cargo 清单文件。
fn collect_pack_files(
    dir: &Path,
    exclude_cargo_sources: bool,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    let walker = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !is_ignored_source_dir_entry(entry, dir, exclude_cargo_sources));
    for entry in walker {
        let entry = entry.map_err(|e| anyhow::anyhow!("遍历打包目录失败: {e}"))?;
        if entry.file_type().is_symlink() {
            anyhow::bail!("打包目录内不允许包含符号链接: {}", entry.path().display());
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(dir)?;
        let safe_rel =
            validate_relative_package_path(&rel.to_string_lossy()).map_err(anyhow::Error::msg)?;
        files.insert(path_to_slash(&safe_rel), entry.path().to_path_buf());
    }
    Ok(files)
}

/// 校验并将清单中的相对子路径规范化为 `/` 分隔形式（如 `./bin/a.exe` → `bin/a.exe`）。
fn normalize_manifest_rel_path(raw: &str) -> Result<String> {
    let safe_rel = validate_relative_package_path(raw).map_err(anyhow::Error::msg)?;
    Ok(path_to_slash(&safe_rel))
}

/// 为单个 zip 打包条目构造权限选项：
/// - 凡匹配 `manifest.runtime.command`（含 `--build` 注入产物或无扩展名清单对应的 `.exe`），均统一设置 `0o755`；
/// - 在 Unix 平台下对其他具备可执行位的文件保留源元数据中的权限位。
///
/// 参数：`base` - 基础 zip 条目选项；`rel_slash` - 条目规范相对路径；`abs_path` - 源磁盘路径；
///       `cmd_rel` - 规范化后的 `manifest.runtime.command`；`injected_key` - `--build` 注入条目的相对路径（若有）。
/// 返回：附带合适 Unix 权限位的 `SimpleFileOptions`。
fn entry_zip_options(
    base: SimpleFileOptions,
    rel_slash: &str,
    abs_path: &Path,
    cmd_rel: &str,
    injected_key: Option<&str>,
) -> SimpleFileOptions {
    let is_command = injected_key == Some(rel_slash)
        || rel_slash.eq_ignore_ascii_case(cmd_rel)
        || (!cmd_rel.to_ascii_lowercase().ends_with(".exe")
            && rel_slash.eq_ignore_ascii_case(&format!("{cmd_rel}.exe")));
    if is_command {
        // 显式写入 System::Unix，确保在 Windows 上打包的 zip 在 Linux/macOS 解压时
        // 不会因默认 System::Dos 丢弃 0o755 可执行权限位。
        return base.system(zip::System::Unix).unix_permissions(0o755);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(abs_path) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o111 != 0 {
                return base.system(zip::System::Unix).unix_permissions(mode);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = abs_path;

    base
}

/// 判断规范相对路径是否位于 `i18n/` 目录下。
fn is_i18n_entry(slash_rel: &str) -> bool {
    slash_rel.starts_with("i18n/") && slash_rel.len() > "i18n/".len()
}

/// 剥离 Windows `canonicalize()` 产出的 `\\?\` 前缀以便终端展示。
fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        raw.into_owned()
    }
}

/// 按上限有界读取输入流至内存（超出即报错，防止大文件 OOM）。
fn read_bounded_vec<R: Read>(reader: &mut R, max_bytes: u64, label: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        anyhow::bail!("文件 '{label}' 超过 {max_bytes} 字节上限");
    }
    Ok(buf)
}

/// 从 `reader` 有界复制至 `writer`，严格按实测字节限制防止 Zip Bomb。
fn copy_bounded<R: Read, W: Write>(reader: &mut R, writer: &mut W, limit: u64) -> Result<u64> {
    let mut limited = reader.take(limit.saturating_add(1));
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > limit {
            anyhow::bail!("读取字节数超过上限 ({limit})");
        }
        writer.write_all(&buf[..n])?;
    }
    Ok(total)
}

/// 判断 zip 条目是否为符号链接。
fn is_zip_entry_symlink<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> bool {
    entry.is_symlink()
        || entry
            .unix_mode()
            .is_some_and(|m| (m & 0o170000) == 0o120000)
}

/// 将用户输入的目录名规整为符合 `PLUGIN_ID_RE` 末段约束的 slug。
fn sanitize_plugin_slug(raw: &str) -> String {
    let mut slug = String::new();
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '-' || lower == '_' {
            slug.push(lower);
        } else {
            slug.push('-');
        }
    }
    let trimmed = slug.trim_matches(|c| c == '-' || c == '_');
    let base = if trimmed.is_empty() {
        "plugin".to_string()
    } else {
        trimmed.to_string()
    };
    if base.starts_with(|c: char| c.is_ascii_lowercase()) {
        base
    } else {
        format!("p-{base}")
    }
}

/// 将 slug 转为适合展示的插件标题。
fn humanize_slug(slug: &str) -> String {
    slug.split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 解析 `--sdk-path` 指向的本地 `plugin-api` 与 `plugin-sdk-rust` crate 目录。
///
/// 参数：`sdk_path` - Hare 仓库根目录（含 `crates/plugin-api`）或 `crates/` 目录（直接含 `plugin-api`）。
/// 返回：`(plugin_api_dir, plugin_sdk_rust_dir)`；目录结构不匹配时返回可读错误。
fn resolve_sdk_crate_dirs(sdk_path: &Path) -> Result<(PathBuf, PathBuf)> {
    let from_repo_root = (
        sdk_path.join("crates").join("plugin-api"),
        sdk_path.join("crates").join("plugin-sdk-rust"),
    );
    if from_repo_root.0.join("Cargo.toml").is_file()
        && from_repo_root.1.join("Cargo.toml").is_file()
    {
        return Ok(from_repo_root);
    }

    let from_crates_dir = (
        sdk_path.join("plugin-api"),
        sdk_path.join("plugin-sdk-rust"),
    );
    if from_crates_dir.0.join("Cargo.toml").is_file()
        && from_crates_dir.1.join("Cargo.toml").is_file()
    {
        return Ok(from_crates_dir);
    }

    anyhow::bail!(
        "--sdk-path 无效 ({})：未找到 plugin-api 与 plugin-sdk-rust，请指向 Hare 仓库根目录或其 crates/ 目录",
        sdk_path.display()
    )
}

/// 将本地路径格式化为安全的 TOML 基础字符串字面量（统一使用 `/` 分隔符）。
///
/// 参数：`path` - 本地文件系统路径。
/// 返回：带双引号的 TOML 字符串字面量。
fn toml_path_literal(path: &Path) -> Result<String> {
    let normalized = path.to_string_lossy().replace('\\', "/");
    serde_json::to_string(&normalized).context("序列化 SDK 本地路径失败")
}

/// 生成脚手架 `Cargo.toml`。
///
/// 参数：`slug` - 插件 crate 名称；`sdk_dirs` - 可选本地 `(plugin-api, plugin-sdk-rust)` 目录对，
///       为 `None` 时默认引用 Hare GitHub 仓库的 git 依赖。
/// 返回：完整的 `Cargo.toml` 文本。
fn render_scaffold_cargo(slug: &str, sdk_dirs: Option<&(PathBuf, PathBuf)>) -> Result<String> {
    let sdk_deps = match sdk_dirs {
        Some((api_dir, sdk_dir)) => format!(
            "hare-plugin-api = {{ path = {} }}\nhare-plugin-sdk-rust = {{ path = {} }}",
            toml_path_literal(api_dir)?,
            toml_path_literal(sdk_dir)?,
        ),
        None => format!(
            "hare-plugin-api = {{ git = \"{DEFAULT_SDK_GIT_REPO}\" }}\nhare-plugin-sdk-rust = {{ git = \"{DEFAULT_SDK_GIT_REPO}\" }}"
        ),
    };
    Ok(format!(
        r#"[package]
name = "{slug}"
version = "0.1.0"
edition = "2024"
license = "Apache-2.0"

[dependencies]
async-trait = "0.1"
{sdk_deps}
serde_json = "1"
"#
    ))
}

/// 生成脚手架 `manifest.toml`（声明 3.0 协议版本与安全默认权限）。
fn render_scaffold_manifest(
    plugin_id: &str,
    slug: &str,
    display_name: &str,
    kind: ScaffoldKind,
) -> String {
    let mut out = format!(
        r#"[plugin]
id = "{plugin_id}"
name = "{display_name}"
version = "0.1.0"
protocolVersion = "3.0"
description = "Hare 3.0 {kind_name} plugin"
author = "Hare Plugin Author"
supportedOs = ["windows", "linux", "macos"]
"#,
        kind_name = kind.as_str()
    );

    match kind {
        ScaffoldKind::Inline => {
            out.push_str(&format!(
                r#"mode = "inline"
triggerKeywords = ["{slug}"]
priority = 100

[runtime]
command = "./bin/{slug}.exe"

[components]
provides = ["plugin"]

[permissions]
allow = []
"#
            ));
        }
        ScaffoldKind::Panel => {
            out.push_str(&format!(
                r#"mode = "panel"
triggerKeywords = ["{slug}"]
priority = 100

[runtime]
command = "./bin/{slug}.exe"

[components]
provides = ["plugin"]

[ui]
panelEntry = "ui/panel.js"

[permissions]
allow = []
"#
            ));
        }
        ScaffoldKind::Datasource => {
            out.push_str(&format!(
                r#"
[runtime]
command = "./bin/{slug}.exe"

[components]
provides = ["data_source"]

[permissions]
allow = []
"#
            ));
        }
    }

    out
}

/// 生成脚手架 `src/main.rs`（统一采用 3.0 `PluginApp::builder()` 入口）。
fn render_scaffold_main(plugin_id: &str, display_name: &str, kind: ScaffoldKind) -> String {
    match kind {
        ScaffoldKind::Inline => format!(
            r#"use std::sync::Arc;

use async_trait::async_trait;
use hare_plugin_api::config::{{ComponentCore, ComponentType, Configurable, SettingDefinition}};
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{{
    ListItem, Plugin, PluginContext, PluginError, PluginHandle, Query, QueryResponse, ResultAction,
}};
use hare_plugin_sdk_rust::PluginApp;
use serde_json::Value;

struct ScaffoldPlugin {{
    core: ComponentCore,
}}

impl ScaffoldPlugin {{
    fn new() -> Self {{
        Self {{
            core: ComponentCore::new(
                "{plugin_id}".to_string(),
                "{display_name}".to_string(),
                "Hare 3.0 inline plugin".to_string(),
                ComponentType::Plugin,
                100,
            ),
        }}
    }}
}}

#[async_trait]
impl Configurable for ScaffoldPlugin {{
    fn core(&self) -> &ComponentCore {{
        &self.core
    }}

    fn setting_schema(&self) -> Vec<SettingDefinition> {{
        Vec::new()
    }}
}}

#[async_trait]
impl Plugin for ScaffoldPlugin {{
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {{
        Ok(())
    }}

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {{
        let item = ListItem {{
            id: 1,
            title: if query.search_term.trim().is_empty() {{
                ctx.t_key("greeting")
            }} else {{
                format!("{{}}: {{}}", "{display_name}", query.search_term.trim())
            }},
            subtitle: "{plugin_id}".to_string(),
            icon: IconRequest::Data(String::new()),
            score: 100.0,
            actions: vec![ResultAction {{
                id: "default".to_string(),
                label: "Run".to_string(),
                icon: IconRequest::Data(String::new()),
                is_default: true,
                shortcut_key: String::new(),
                enters_session: false,
                keep_window_open: false,
            }}],
            target_type: "Plugin".to_string(),
            user_arg_count: 0,
            has_system_params: false,
            trigger_keywords: Vec::new(),
            source_badge: None,
            plugin_trigger: None,
        }};
        Ok(QueryResponse::List {{ results: vec![item] }})
    }}

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        _action_id: &str,
        _payload: Value,
    ) -> Result<(), PluginError> {{
        Ok(())
    }}
}}

fn main() {{
    hare_plugin_sdk_rust::init();
    PluginApp::builder()
        .with_plugin(ScaffoldPlugin::new())
        .run();
}}
"#
        ),
        ScaffoldKind::Panel => format!(
            r#"use std::sync::Arc;

use async_trait::async_trait;
use hare_plugin_api::config::{{ComponentCore, ComponentType, Configurable, SettingDefinition}};
use hare_plugin_api::{{
    Plugin, PluginContext, PluginError, PluginHandle, Query, QueryResponse,
}};
use hare_plugin_sdk_rust::PluginApp;
use serde_json::Value;

struct ScaffoldPanelPlugin {{
    core: ComponentCore,
}}

impl ScaffoldPanelPlugin {{
    fn new() -> Self {{
        Self {{
            core: ComponentCore::new(
                "{plugin_id}".to_string(),
                "{display_name}".to_string(),
                "Hare 3.0 panel plugin".to_string(),
                ComponentType::Plugin,
                100,
            ),
        }}
    }}
}}

#[async_trait]
impl Configurable for ScaffoldPanelPlugin {{
    fn core(&self) -> &ComponentCore {{
        &self.core
    }}

    fn setting_schema(&self) -> Vec<SettingDefinition> {{
        Vec::new()
    }}
}}

#[async_trait]
impl Plugin for ScaffoldPanelPlugin {{
    async fn init(
        &self,
        _ctx: &PluginContext,
        _handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {{
        Ok(())
    }}

    async fn query(
        &self,
        _ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {{
        Ok(QueryResponse::CustomPanel {{
            panel_type: "main".to_string(),
            data: serde_json::json!({{
                "query": query.search_term,
                "title": "{display_name}",
            }}),
            actions: Vec::new(),
            keep_search_bar: true,
        }})
    }}

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        _action_id: &str,
        _payload: Value,
    ) -> Result<(), PluginError> {{
        Ok(())
    }}
}}

fn main() {{
    hare_plugin_sdk_rust::init();
    PluginApp::builder()
        .with_plugin(ScaffoldPanelPlugin::new())
        .run();
}}
"#
        ),
        ScaffoldKind::Datasource => format!(
            r#"use async_trait::async_trait;
use hare_plugin_api::config::{{ComponentCore, ComponentType, Configurable, SettingDefinition}};
use hare_plugin_api::{{CachedCandidateData, DataSource}};
use hare_plugin_sdk_rust::PluginApp;

struct ScaffoldDataSource {{
    core: ComponentCore,
}}

impl ScaffoldDataSource {{
    fn new() -> Self {{
        Self {{
            core: ComponentCore::new(
                "{plugin_id}.source".to_string(),
                "{display_name} Source".to_string(),
                "Hare 3.0 data source component".to_string(),
                ComponentType::DataSource,
                100,
            ),
        }}
    }}
}}

#[async_trait]
impl Configurable for ScaffoldDataSource {{
    fn core(&self) -> &ComponentCore {{
        &self.core
    }}

    fn setting_schema(&self) -> Vec<SettingDefinition> {{
        Vec::new()
    }}
}}

#[async_trait]
impl DataSource for ScaffoldDataSource {{
    async fn fetch_candidates(&self) -> CachedCandidateData {{
        CachedCandidateData::new()
    }}
}}

fn main() {{
    hare_plugin_sdk_rust::init();
    PluginApp::builder()
        .with_data_source(ScaffoldDataSource::new())
        .run();
}}
"#
        ),
    }
}

/// 生成 `Panel` 模板默认 `ui/panel.js` 脚本（遵循 `gpui-shell 0.12.0` 与 `gpui-kit` 约定）。
fn render_scaffold_panel_js(display_name: &str) -> String {
    format!(
        r#"import {{ View, div }} from "gpui-kit";
import * as hare from "hare";

export default class Panel extends View {{
  render(cx) {{
    const colors = cx.theme().colors;
    const snap = hare.session();
    const query = snap?.query ?? "";

    return div()
      .size_full()
      .p(16)
      .bg(colors.background)
      .text_color(colors.foreground)
      .child(div().text_base().font_semibold().child("{display_name}"))
      .child(div().text_sm().text_color(colors.muted_foreground).child(query));
  }}
}}
"#,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn offline_new_validate_and_pack_roundtrip_succeeds() {
        let temp = tempfile::tempdir().expect("create tempdir");
        for (name, kind) in [
            ("my-plugin", ScaffoldKind::Inline),
            ("my-panel", ScaffoldKind::Panel),
            ("my-source", ScaffoldKind::Datasource),
        ] {
            let scaffold = scaffold_new(name, kind, temp.path(), None)
                .unwrap_or_else(|e| panic!("scaffold {name} failed: {e}"));
            let plugin_dir = PathBuf::from(&scaffold.target_dir);
            assert!(plugin_dir.join("manifest.toml").is_file());
            assert!(plugin_dir.join("src").join("main.rs").is_file());
            assert!(plugin_dir.join("i18n").join("zh-Hans.json").is_file());
            assert!(plugin_dir.join("i18n").join("en.json").is_file());
            let cargo_toml =
                std::fs::read_to_string(plugin_dir.join("Cargo.toml")).expect("read Cargo.toml");
            assert!(
                cargo_toml.contains(&format!("git = \"{DEFAULT_SDK_GIT_REPO}\"")),
                "default scaffold Cargo.toml must reference Hare git repo: {cargo_toml}"
            );
            let main_rs = std::fs::read_to_string(plugin_dir.join("src").join("main.rs"))
                .expect("read main.rs");
            assert!(main_rs.contains("hare_plugin_sdk_rust::init();"));
            assert!(main_rs.contains("PluginApp::builder()"));
            if kind == ScaffoldKind::Panel {
                let panel_js = std::fs::read_to_string(plugin_dir.join("ui").join("panel.js"))
                    .expect("read ui/panel.js");
                assert!(
                    panel_js.contains(r#"from "gpui-kit""#),
                    "panel.js must import from gpui-kit: {panel_js}"
                );
                assert!(
                    panel_js.contains("extends View"),
                    "panel.js must extend View: {panel_js}"
                );
            }
            let manifest_txt =
                std::fs::read_to_string(plugin_dir.join("manifest.toml")).expect("read manifest");
            assert!(manifest_txt.contains("protocolVersion = \"3.0\""));

            let dir_report = validate_package(&plugin_dir)
                .unwrap_or_else(|e| panic!("validate {name} dir failed: {e}"));
            assert!(dir_report.valid);
            assert_eq!(dir_report.plugin_id, scaffold.plugin_id);

            let out_zip = temp.path().join(format!("{name}.zip"));
            // 缺少编译产物时 pack 必须拒绝，防止产出不可安装的空壳 zip；且对 Cargo 工程提示 --build
            let missing_bin_err = pack_package(&plugin_dir, Some(&out_zip))
                .expect_err("缺少 runtime.command 时 pack 必须拒绝");
            assert!(
                missing_bin_err.to_string().contains("runtime.command")
                    && missing_bin_err.to_string().contains("--build"),
                "pack 报错应指明缺失 runtime.command 并建议 --build: {missing_bin_err}"
            );

            // 放入可执行产物后 pack 与 zip 校验均应通过
            let bin_dir = plugin_dir.join("bin");
            std::fs::create_dir_all(&bin_dir).expect("create bin dir");
            std::fs::write(bin_dir.join(format!("{name}.exe")), b"stub-bin")
                .expect("write stub executable");

            let pack_report = pack_package(&plugin_dir, Some(&out_zip))
                .unwrap_or_else(|e| panic!("pack {name} dir failed: {e}"));
            assert_eq!(pack_report.plugin_id, scaffold.plugin_id);
            assert!(out_zip.is_file());

            let zip_report = validate_package(&out_zip)
                .unwrap_or_else(|e| panic!("validate {name} zip failed: {e}"));
            assert!(zip_report.valid);
            assert_eq!(zip_report.plugin_id, scaffold.plugin_id);
        }

        // 源码目录存在本地 Cargo `target/` 构建产物时，validate 与 pack 必须自动跳过而非报超大或打包进 zip。
        let dir_with_target = temp.path().join("my-plugin");
        let rlib_dir = dir_with_target.join("target").join("debug");
        std::fs::create_dir_all(&rlib_dir).expect("create target/debug");
        std::fs::write(rlib_dir.join("dummy.rlib"), b"compiled-artifact")
            .expect("write target file");
        let val_with_target =
            validate_package(&dir_with_target).expect("validate should skip target/");
        assert!(val_with_target.valid);
        let packed_with_target = temp.path().join("with-target.zip");
        pack_package(&dir_with_target, Some(&packed_with_target))
            .expect("pack should skip target/");
        let zip_file = std::fs::File::open(&packed_with_target).expect("open packed zip");
        let mut archive = ZipArchive::new(zip_file).expect("read packed zip");
        for i in 0..archive.len() {
            let name = archive
                .by_index(i)
                .expect("zip entry")
                .name()
                .expect("zip entry name")
                .into_owned();
            assert!(
                !name.starts_with("target/"),
                "pack 不应把 target/ 打入 zip: {name}"
            );
        }

        let plugin_dir = temp.path().join("my-plugin");

        // 篡改 zip：注入真实符号链接条目（add_symlink 写入 S_IFLNK），validate 必须拒绝。
        let symlink_zip = temp.path().join("tampered-symlink.zip");
        {
            let file = std::fs::File::create(&symlink_zip).expect("create symlink zip");
            let mut zw = ZipWriter::new(file);
            let manifest_bytes =
                std::fs::read(plugin_dir.join("manifest.toml")).expect("read manifest");
            zw.start_file("manifest.toml", SimpleFileOptions::default())
                .expect("start manifest");
            zw.write_all(&manifest_bytes).expect("write manifest");

            zw.add_symlink("bin/evil-link", "/etc/passwd", SimpleFileOptions::default())
                .expect("add symlink");
            zw.finish().expect("finish symlink zip");
        }
        assert!(
            validate_package(&symlink_zip).is_err(),
            "包含符号链接条目的 zip 必须校验失败"
        );

        // 篡改 zip：注入非法权限声明，validate 必须拒绝。
        let bad_perm_zip = temp.path().join("tampered-perm.zip");
        {
            let file = std::fs::File::create(&bad_perm_zip).expect("create bad perm zip");
            let mut zw = ZipWriter::new(file);
            let bad_manifest = r#"
[plugin]
id = "com.example.badperm"
name = "Bad Perm"
version = "0.1.0"
description = "bad permission test"
author = "tester"
mode = "inline"
triggerKeywords = ["bp"]
supportedOs = ["windows"]
priority = 100

[runtime]
command = "./bin/bad-perm.exe"

[components]
provides = ["plugin"]

[permissions]
allow = ["root_access"]
"#;
            zw.start_file("manifest.toml", SimpleFileOptions::default())
                .expect("start bad manifest");
            zw.write_all(bad_manifest.as_bytes())
                .expect("write bad manifest");
            zw.finish().expect("finish bad perm zip");
        }
        assert!(
            validate_package(&bad_perm_zip).is_err(),
            "包含非法权限声明的 zip 必须校验失败"
        );

        // 篡改 zip：路径穿越 ../evil.txt 与坏 i18n JSON 必须拒绝。
        let traversal_zip = temp.path().join("tampered-traversal.zip");
        {
            let file = std::fs::File::create(&traversal_zip).expect("create traversal zip");
            let mut zw = ZipWriter::new(file);
            let manifest_bytes =
                std::fs::read(plugin_dir.join("manifest.toml")).expect("read manifest");
            zw.start_file("manifest.toml", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(&manifest_bytes).unwrap();
            zw.start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"evil").unwrap();
            zw.finish().unwrap();
        }
        assert!(validate_package(&traversal_zip).is_err());

        let bad_i18n_zip = temp.path().join("tampered-i18n.zip");
        {
            let file = std::fs::File::create(&bad_i18n_zip).expect("create bad i18n zip");
            let mut zw = ZipWriter::new(file);
            let manifest_bytes =
                std::fs::read(plugin_dir.join("manifest.toml")).expect("read manifest");
            zw.start_file("manifest.toml", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(&manifest_bytes).unwrap();
            zw.start_file("i18n/en.json", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(br#"{"not_string": [1, 2, 3]}"#).unwrap();
            zw.finish().unwrap();
        }
        assert!(validate_package(&bad_i18n_zip).is_err());
    }

    #[test]
    fn pack_package_rejects_non_zip_output_without_touching_existing_file() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let scaffold =
            scaffold_new("safe-pack", ScaffoldKind::Inline, temp.path(), None).expect("scaffold");
        let plugin_dir = PathBuf::from(&scaffold.target_dir);

        let existing_txt = temp.path().join("important.txt");
        std::fs::write(&existing_txt, b"do not delete me").expect("write existing file");

        let err = pack_package(&plugin_dir, Some(&existing_txt))
            .expect_err("non-.zip output path must be rejected");
        assert!(
            err.to_string().contains(".zip"),
            "error should mention .zip requirement, got: {err}"
        );
        assert_eq!(
            std::fs::read(&existing_txt).expect("existing file must remain intact"),
            b"do not delete me"
        );

        let existing_dir = temp.path().join("already.zip");
        std::fs::create_dir_all(&existing_dir).expect("create dir named already.zip");
        assert!(
            pack_package(&plugin_dir, Some(&existing_dir)).is_err(),
            "directory output path must be rejected"
        );
        assert!(existing_dir.is_dir());
    }

    #[test]
    fn validate_package_accepts_protocol_version_3_1_and_rejects_2_0_and_4_0() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let scaffold =
            scaffold_new("pv-test", ScaffoldKind::Inline, temp.path(), None).expect("scaffold");
        let plugin_dir = PathBuf::from(&scaffold.target_dir);
        let manifest_path = plugin_dir.join("manifest.toml");
        let base_manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");

        // 3.1 与 3.0 同属 major=3，应通过离线 validate
        let v31_manifest =
            base_manifest.replace(r#"protocolVersion = "3.0""#, r#"protocolVersion = "3.1""#);
        std::fs::write(&manifest_path, &v31_manifest).expect("write 3.1 manifest");
        let report = validate_package(&plugin_dir).expect("protocolVersion=3.1 应兼容通过");
        assert!(report.valid);

        // 2.0 与 4.0 跨越主版本，必须拒绝
        for bad_ver in ["2.0", "4.0"] {
            let bad_manifest = base_manifest.replace(
                r#"protocolVersion = "3.0""#,
                &format!(r#"protocolVersion = "{bad_ver}""#),
            );
            std::fs::write(&manifest_path, &bad_manifest).expect("write bad manifest");
            assert!(
                validate_package(&plugin_dir).is_err(),
                "protocolVersion={bad_ver} 必须被 hare plugins validate 拒绝"
            );
        }
    }

    #[test]
    fn build_pack_helpers_exclude_cargo_sources_and_resolve_binary() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let scaffold =
            scaffold_new("clean-pack", ScaffoldKind::Panel, temp.path(), None).expect("scaffold");
        let plugin_dir = PathBuf::from(&scaffold.target_dir);
        std::fs::write(plugin_dir.join("Cargo.lock"), b"# lock").expect("write lock");
        std::fs::create_dir_all(plugin_dir.join("tests")).expect("create tests dir");
        std::fs::write(plugin_dir.join("tests").join("it.rs"), b"").expect("write test");

        // exclude_cargo_sources=true 时必须过滤 Cargo.toml/Cargo.lock/src/tests，仅保留运行时资产
        let files = collect_pack_files(&plugin_dir, true).expect("collect pack files");
        assert!(files.contains_key("manifest.toml"));
        assert!(files.contains_key("ui/panel.js"));
        assert!(files.contains_key("i18n/zh-Hans.json"));
        assert!(!files.contains_key("Cargo.toml"));
        assert!(!files.contains_key("Cargo.lock"));
        assert!(!files.keys().any(|k| k.starts_with("src/")));
        assert!(!files.keys().any(|k| k.starts_with("tests/")));

        // 定位 Cargo 编译产物：精确匹配及 Windows 无后缀回退
        let profile_dir = temp.path().join("target").join("release");
        std::fs::create_dir_all(&profile_dir).expect("create release dir");
        std::fs::write(profile_dir.join("clean-pack.exe"), b"bin").expect("write bin");

        let (zip_rel, abs_path) =
            resolve_cargo_built_binary(&profile_dir, "bin/clean-pack.exe", "clean-pack.exe")
                .expect("exact match");
        assert_eq!(zip_rel, "bin/clean-pack.exe");
        assert_eq!(abs_path, profile_dir.join("clean-pack.exe"));

        #[cfg(windows)]
        {
            let (zip_rel_fb, abs_fb) =
                resolve_cargo_built_binary(&profile_dir, "bin/clean-pack", "clean-pack")
                    .expect("windows .exe fallback");
            assert_eq!(zip_rel_fb, "bin/clean-pack.exe");
            assert_eq!(abs_fb, profile_dir.join("clean-pack.exe"));
        }

        // 无 Cargo.toml 的目录使用 --build 必须明确报错
        let non_cargo_dir = temp.path().join("no-cargo");
        std::fs::create_dir_all(non_cargo_dir.join("ui")).expect("create non-cargo ui dir");
        std::fs::write(
            non_cargo_dir.join("manifest.toml"),
            std::fs::read(plugin_dir.join("manifest.toml")).unwrap(),
        )
        .expect("copy manifest");
        std::fs::write(
            non_cargo_dir.join("ui").join("panel.js"),
            std::fs::read(plugin_dir.join("ui").join("panel.js")).unwrap(),
        )
        .expect("copy panel.js");
        let err = pack_package_with_options(
            &non_cargo_dir,
            Some(&temp.path().join("out.zip")),
            PackOptions {
                build: true,
                debug: false,
            },
        )
        .expect_err("missing Cargo.toml with --build must fail");
        assert!(
            err.to_string().contains("Cargo.toml"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn scaffold_new_supports_local_sdk_path_and_rejects_invalid_dir() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let fake_repo = temp.path().join("fake-hare");
        let api_dir = fake_repo.join("crates").join("plugin-api");
        let sdk_dir = fake_repo.join("crates").join("plugin-sdk-rust");
        std::fs::create_dir_all(&api_dir).expect("create api dir");
        std::fs::create_dir_all(&sdk_dir).expect("create sdk dir");
        std::fs::write(
            api_dir.join("Cargo.toml"),
            "[package]\nname = \"hare-plugin-api\"\n",
        )
        .expect("write api Cargo.toml");
        std::fs::write(
            sdk_dir.join("Cargo.toml"),
            "[package]\nname = \"hare-plugin-sdk-rust\"\n",
        )
        .expect("write sdk Cargo.toml");

        // 传入仓库根目录
        let from_root = scaffold_new(
            "local-a",
            ScaffoldKind::Inline,
            temp.path(),
            Some(&fake_repo),
        )
        .expect("scaffold with repo root sdk-path");
        let cargo_a =
            std::fs::read_to_string(PathBuf::from(&from_root.target_dir).join("Cargo.toml"))
                .expect("read Cargo.toml");
        assert!(
            cargo_a.contains("hare-plugin-api = { path = ")
                && cargo_a.contains("/crates/plugin-api\"")
                && cargo_a.contains("hare-plugin-sdk-rust = { path = ")
                && cargo_a.contains("/crates/plugin-sdk-rust\""),
            "unexpected Cargo.toml from repo root: {cargo_a}"
        );

        // 传入 crates/ 目录
        let crates_dir = fake_repo.join("crates");
        let from_crates = scaffold_new(
            "local-b",
            ScaffoldKind::Inline,
            temp.path(),
            Some(&crates_dir),
        )
        .expect("scaffold with crates dir sdk-path");
        let cargo_b =
            std::fs::read_to_string(PathBuf::from(&from_crates.target_dir).join("Cargo.toml"))
                .expect("read Cargo.toml");
        assert!(
            cargo_b.contains("hare-plugin-api = { path = ")
                && cargo_b.contains("hare-plugin-sdk-rust = { path = "),
            "unexpected Cargo.toml from crates dir: {cargo_b}"
        );

        // 无效路径必须报错且不留下半成品目录
        let bad_sdk = temp.path().join("not-a-repo");
        std::fs::create_dir_all(&bad_sdk).expect("create bad dir");
        assert!(
            scaffold_new(
                "local-bad",
                ScaffoldKind::Inline,
                temp.path(),
                Some(&bad_sdk)
            )
            .is_err(),
            "invalid --sdk-path must fail"
        );
        assert!(
            !temp.path().join("local-bad").exists(),
            "failed scaffold should not create target directory"
        );
    }

    /// 未使用 `--build` 直接打包已编译目录时，`manifest.runtime.command` 对应 zip 条目也必须带有 `0o755` 可执行权限。
    #[test]
    fn pack_without_build_sets_executable_unix_permissions_on_runtime_command() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let plugin_dir = temp.path().join("demo-plugin");
        std::fs::create_dir_all(plugin_dir.join("bin")).expect("create bin dir");
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            r#"
[plugin]
id = "com.example.perm-test"
name = "Perm Test"
version = "1.0.0"
protocolVersion = "3.0"
description = "permission test"
author = "tester"
supportedOs = ["windows", "linux"]
mode = "inline"
triggerKeywords = ["pt"]
priority = 100

[runtime]
command = "./bin/perm-plugin"

[components]
provides = ["plugin"]
"#,
        )
        .expect("write manifest");
        std::fs::write(plugin_dir.join("bin").join("perm-plugin"), b"fake-elf").expect("write bin");

        let out_zip = temp.path().join("perm-test.zip");
        pack_package(&plugin_dir, Some(&out_zip)).expect("pack without --build should succeed");

        let file = std::fs::File::open(&out_zip).expect("open output zip");
        let mut archive = ZipArchive::new(file).expect("read output zip");

        let bin_entry = archive
            .by_name("bin/perm-plugin")
            .expect("bin/perm-plugin entry exists");
        let bin_mode = bin_entry
            .unix_mode()
            .expect("command entry must have unix_mode")
            & 0o777;
        assert_eq!(bin_mode, 0o755, "runtime.command 必须写入 0o755 可执行权限");
        drop(bin_entry);

        let manifest_entry = archive
            .by_name("manifest.toml")
            .expect("manifest.toml entry exists");
        if let Some(m) = manifest_entry.unix_mode() {
            assert_eq!(m & 0o111, 0, "manifest.toml 不应带有可执行位");
        }
    }
}
