use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::ZipWriter;
use zip::write::FileOptions;

#[derive(Clone, Debug, ValueEnum)]
enum Architecture {
    /// x86_64 架构
    X64,
    /// ARM64 架构
    Arm64,
    /// 所有架构
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetArch {
    X86_64,
    AArch64,
}

impl TargetArch {
    fn triple(self) -> &'static str {
        match self {
            TargetArch::X86_64 => "x86_64-pc-windows-msvc",
            TargetArch::AArch64 => "aarch64-pc-windows-msvc",
        }
    }

    fn label(self) -> &'static str {
        match self {
            TargetArch::X86_64 => "x64",
            TargetArch::AArch64 => "arm64",
        }
    }

    fn display(self) -> &'static str {
        match self {
            TargetArch::X86_64 => "x64",
            TargetArch::AArch64 => "ARM64",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BuildTarget {
    arch: TargetArch,
}

#[derive(Clone, Copy, Debug)]
enum BuildKind {
    Installer,
    Portable,
}

impl BuildKind {
    fn description(self) -> &'static str {
        match self {
            BuildKind::Installer => "安装包",
            BuildKind::Portable => "便携版",
        }
    }

    fn item_label(self) -> &'static str {
        match self {
            BuildKind::Installer => "安装包",
            BuildKind::Portable => "便携包",
        }
    }
}

fn expand_architecture(arch: &Architecture) -> Vec<TargetArch> {
    match arch {
        Architecture::X64 => vec![TargetArch::X86_64],
        Architecture::Arm64 => vec![TargetArch::AArch64],
        Architecture::All => vec![TargetArch::X86_64, TargetArch::AArch64],
    }
}

fn collect_build_targets(arch: &Architecture) -> Vec<BuildTarget> {
    expand_architecture(arch)
        .into_iter()
        .map(|target_arch| BuildTarget { arch: target_arch })
        .collect()
}

/// 生成 Windows 安装包产物文件名。
///
/// 参数：`version` 为应用语义版本号；`arch` 为目标架构。
/// 返回：符合统一发布命名规范的安装包文件名。
fn windows_installer_filename(version: &str, arch: TargetArch) -> String {
    format!("Hare-{version}-windows-{}-setup.exe", arch.label())
}

/// 生成 Windows 便携版产物文件名。
///
/// 参数：`version` 为应用语义版本号；`arch` 为目标架构。
/// 返回：符合统一发布命名规范的便携版压缩包文件名。
fn windows_portable_filename(version: &str, arch: TargetArch) -> String {
    format!("Hare-{version}-windows-{}-portable.zip", arch.label())
}

fn print_build_plan(kind: BuildKind, targets: &[BuildTarget], version: &str) -> Result<()> {
    if targets.is_empty() {
        println!("⚠️ 当前命令未匹配到任何 {} 构建目标。", kind.description());
        return Ok(());
    }

    // 安装包由 Inno Setup 生成，文件名与脚本定义保持一致。
    println!("📋 将构建以下 {}:", kind.description());
    for target in targets {
        println!(
            "  ▶️ {} | 架构: {}",
            kind.item_label(),
            target.arch.display(),
        );

        match kind {
            BuildKind::Installer => {
                let setup_name = windows_installer_filename(version, target.arch);
                println!("      • {}", setup_name);
            }
            BuildKind::Portable => {
                let zip_name = windows_portable_filename(version, target.arch);
                println!("      • {}", zip_name);
            }
        }
    }

    Ok(())
}

#[derive(Parser)]
#[command(name = "xtask")]
#[command(about = "Hare 自动化构建工具")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 构建所有版本
    BuildAll {
        /// 指定构建架构
        #[arg(short, long, value_enum, default_value_t = Architecture::All)]
        arch: Architecture,
    },
    /// 只构建安装包版本
    BuildInstaller {
        /// 指定构建架构
        #[arg(short, long, value_enum, default_value_t = Architecture::All)]
        arch: Architecture,
    },
    /// 只构建便携版本
    BuildPortable {
        /// 指定构建架构
        #[arg(short, long, value_enum, default_value_t = Architecture::All)]
        arch: Architecture,
    },
    /// 仅编译二进制产物（主程序、索引守护进程与 CLI）
    BuildBinaries {
        /// 指定构建架构
        #[arg(short, long, value_enum, default_value_t = Architecture::All)]
        arch: Architecture,
        /// 启用便携版特性（将数据目录解析到可执行文件同级目录）
        #[arg(long)]
        portable: bool,
    },
    /// 使用已编译二进制打包安装包
    PackInstaller {
        /// 指定打包架构
        #[arg(short, long, value_enum, default_value_t = Architecture::All)]
        arch: Architecture,
    },
    /// 使用已编译二进制打包便携版 ZIP
    PackPortable {
        /// 指定打包架构
        #[arg(short, long, value_enum, default_value_t = Architecture::All)]
        arch: Architecture,
    },
    /// 清理构建产物
    Clean,
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "无法从 CARGO_MANIFEST_DIR 解析仓库根目录",
            )
        })?;
    env::set_current_dir(repo_root)?;
    println!("当前仓库根目录: {}", repo_root.display());

    let cli = Cli::parse();

    match &cli.command {
        Commands::BuildAll { arch } => {
            println!("🚀 开始构建所有版本...");
            let version = get_app_version()?;
            build_installer_versions(arch, &version).await?;
            build_portable_versions(arch, &version).await?;
            println!("✅ 所有版本构建完成！");
        }
        Commands::BuildInstaller { arch } => {
            println!("🚀 开始构建安装包版本...");
            let version = get_app_version()?;
            build_installer_versions(arch, &version).await?;
            println!("✅ 安装包版本构建完成！");
        }
        Commands::BuildPortable { arch } => {
            println!("🚀 开始构建便携版本...");
            let version = get_app_version()?;
            build_portable_versions(arch, &version).await?;
            println!("✅ 便携版本构建完成！");
        }
        Commands::BuildBinaries { arch, portable } => {
            println!(
                "🔨 开始编译二进制产物（{}）...",
                if *portable { "便携版" } else { "安装版" }
            );
            build_binaries_versions(arch, *portable).await?;
            println!("✅ 二进制产物编译完成！");
        }
        Commands::PackInstaller { arch } => {
            println!("📦 开始打包安装包版本...");
            let version = get_app_version()?;
            pack_installer_versions(arch, &version).await?;
            println!("✅ 安装包打包完成！");
        }
        Commands::PackPortable { arch } => {
            println!("📦 开始打包便携版本...");
            let version = get_app_version()?;
            pack_portable_versions(arch, &version).await?;
            println!("✅ 便携版本打包完成！");
        }
        Commands::Clean => {
            println!("🧹 清理构建产物...");
            clean_build_artifacts()?;
            println!("✅ 清理完成！");
        }
    }

    Ok(())
}

/// 仅按指定架构与变体编译二进制产物（主程序、索引守护进程与 CLI）。
///
/// 参数：`arch` 为目标架构集合；`portable` 为 `true` 时为 `hare-gpui` / `hare-cli` 启用 `portable` 特性。
/// 返回：全部目标编译成功返回 `Ok(())`，任一 `cargo build` 失败则返回错误。
async fn build_binaries_versions(arch: &Architecture, portable: bool) -> Result<()> {
    let targets = collect_build_targets(arch);
    for target in targets {
        build_binaries_for_target(target, portable).await?;
    }
    Ok(())
}

/// 为单个目标架构编译 `hare-gpui`、`filesearch-daemon` 与 `hare-cli`。
///
/// 参数：`target` 为目标架构；`portable` 为 `true` 时附加 `--features portable`。
/// 返回：编译全部成功返回 `Ok(())`，命令执行失败返回上下文错误。
async fn build_binaries_for_target(target: BuildTarget, portable: bool) -> Result<()> {
    println!(
        "🔨 编译二进制 ({}) -> 架构: {}",
        if portable { "便携版" } else { "安装版" },
        target.arch.display()
    );

    let mut gpui_args = vec![
        "cargo".to_string(),
        "build".to_string(),
        "-p".to_string(),
        "hare-gpui".to_string(),
        "--release".to_string(),
        "--target".to_string(),
        target.arch.triple().to_string(),
    ];
    if portable {
        gpui_args.push("--features".to_string());
        gpui_args.push("portable".to_string());
    }

    run_command(gpui_args)
        .await
        .with_context(|| format!("构建 hare-gpui 失败: 架构 {}", target.arch.display()))?;

    build_daemon_binary(target.arch).await?;

    // 安装版与便携版都构建 CLI；便携版启用同一 portable feature，使 cli-token 目录与主程序一致。
    build_cli_binary(target.arch, portable).await?;

    Ok(())
}

/// 构建 `hare-fs-daemon.exe`（`filesearch-daemon` crate）。
///
/// 参数：`target_arch` 为目标平台架构。
/// 返回：构建成功返回 `Ok(())`，失败返回带架构说明的错误。
async fn build_daemon_binary(target_arch: TargetArch) -> Result<()> {
    println!("🔨 构建 hare-fs-daemon -> 架构: {}", target_arch.display());

    let args = vec![
        "cargo".to_string(),
        "build".to_string(),
        "-p".to_string(),
        "filesearch-daemon".to_string(),
        "--release".to_string(),
        "--target".to_string(),
        target_arch.triple().to_string(),
    ];

    run_command(args)
        .await
        .with_context(|| format!("构建 hare-fs-daemon 失败: 架构 {}", target_arch.display()))?;

    println!("✅ hare-fs-daemon 构建完成: {}", target_arch.display());
    Ok(())
}

/// 构建安装包版本（编译主程序、守护进程与 CLI 并打包 Inno Setup 安装包）。
async fn build_installer_versions(arch: &Architecture, version: &str) -> Result<()> {
    let targets = collect_build_targets(arch);
    print_build_plan(BuildKind::Installer, &targets, version)?;

    for target in targets {
        build_single_installer(target, version).await?;
    }

    Ok(())
}

/// 仅执行安装包打包步骤（假定对应架构二进制已由 `build-binaries` 编译就绪）。
///
/// 参数：`arch` 为目标架构集合；`version` 为应用语义版本号。
/// 返回：所有架构打包完成返回 `Ok(())`，缺失二进制或 Inno Setup 失败时返回错误。
async fn pack_installer_versions(arch: &Architecture, version: &str) -> Result<()> {
    let targets = collect_build_targets(arch);
    print_build_plan(BuildKind::Installer, &targets, version)?;

    for target in targets {
        pack_single_installer(target, version).await?;
    }

    Ok(())
}

async fn build_single_installer(target: BuildTarget, version: &str) -> Result<()> {
    build_binaries_for_target(target, false).await?;
    pack_single_installer(target, version).await
}

/// 使用已就绪的 `release` 二进制（主程序、索引守护进程与 CLI）运行 Inno Setup 打包。
///
/// 参数：`target` 为目标架构；`version` 为应用版本号。
/// 返回：打包并校验产物存在返回 `Ok(())`，缺失必要输入或打包失败时返回错误。
async fn pack_single_installer(target: BuildTarget, version: &str) -> Result<()> {
    println!("📦 打包安装包 -> 架构: {}", target.arch.display());

    let target_dir = Path::new("target");
    find_release_exe(target_dir, target.arch, APP_EXE_NAME)?;
    find_release_exe(target_dir, target.arch, DAEMON_EXE_NAME)?;
    find_release_exe(target_dir, target.arch, CLI_EXE_NAME)?;
    for doc_file in [
        MITNC_LICENSE_FILE,
        LICENSE_FILE,
        THIRD_PARTY_NOTICES_FILE,
        PRIVACY_FILE,
    ] {
        anyhow::ensure!(Path::new(doc_file).is_file(), "缺少打包必需文件 {doc_file}");
    }

    run_command(vec![
        find_iscc()?,
        format!("/DAppVersion={version}"),
        format!("/DTargetTriple={}", target.arch.triple()),
        format!("/DArchLabel={}", target.arch.label()),
        format!("/DRepoRoot={}", env::current_dir()?.display()),
        "installer/hare.iss".to_string(),
    ])
    .await
    .context("Inno Setup 打包失败")?;

    let setup_name = windows_installer_filename(version, target.arch);
    anyhow::ensure!(
        Path::new(&setup_name).is_file(),
        "Inno Setup 未生成安装包 {setup_name}"
    );
    println!("✅ 已生成安装包 {setup_name}");

    Ok(())
}

/// 构建 hare-cli 二进制文件。
///
/// 参数：`portable` 为 true 时附加 `--features portable`，数据目录解析到 exe 同级。
async fn build_cli_binary(target_arch: TargetArch, portable: bool) -> Result<()> {
    println!(
        "🔨 构建 hare-cli ({}) -> 架构: {}",
        if portable { "便携版" } else { "安装版" },
        target_arch.display()
    );

    let mut args = vec![
        "cargo".to_string(),
        "build".to_string(),
        "-p".to_string(),
        "hare-cli".to_string(),
        "--release".to_string(),
        "--target".to_string(),
        target_arch.triple().to_string(),
    ];
    if portable {
        args.push("--features".to_string());
        args.push("portable".to_string());
    }

    run_command(args)
        .await
        .with_context(|| format!("构建 hare-cli 失败: 架构 {}", target_arch.display()))?;

    println!("✅ hare-cli 构建完成: {}", target_arch.display());
    Ok(())
}

/// 构建便携版本（编译便携版主程序、守护进程与便携 CLI，并统一打入便携 ZIP）。
async fn build_portable_versions(arch: &Architecture, version: &str) -> Result<()> {
    let targets = collect_build_targets(arch);
    print_build_plan(BuildKind::Portable, &targets, version)?;

    for target in targets {
        build_single_portable(target, version).await?;
    }

    Ok(())
}

/// 仅执行便携版 ZIP 打包步骤（假定对应架构便携版主程序、守护进程与便携 CLI 已编译就绪）。
///
/// 参数：`arch` 为目标架构集合；`version` 为应用语义版本号。
/// 返回：所有架构 ZIP 生成完成返回 `Ok(())`，缺失二进制或打包失败返回错误。
async fn pack_portable_versions(arch: &Architecture, version: &str) -> Result<()> {
    let targets = collect_build_targets(arch);
    print_build_plan(BuildKind::Portable, &targets, version)?;

    for target in targets {
        package_portable_variant(target, version).await?;
    }

    Ok(())
}

async fn build_single_portable(target: BuildTarget, version: &str) -> Result<()> {
    build_binaries_for_target(target, true).await?;
    package_portable_variant(target, version).await
}

/// 运行外部命令并校验退出码。
async fn run_command(args: Vec<String>) -> Result<()> {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);

    let output = cmd.output().context("执行命令失败")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("命令执行失败: {}", stderr);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.is_empty() {
        println!("{}", stdout);
    }

    Ok(())
}

/// 主程序可执行文件名（与 app/Cargo.toml 的 bin 名一致）。
const APP_EXE_NAME: &str = "hare-gpui.exe";
/// 特权 NTFS 索引守护进程可执行文件名（与 crates/filesearch-daemon/Cargo.toml 的 bin 名一致）。
const DAEMON_EXE_NAME: &str = "hare-fs-daemon.exe";
/// CLI 可执行文件名（与 hare-cli/Cargo.toml 的 bin 名一致）。
const CLI_EXE_NAME: &str = "hare.exe";
/// 整仓基础许可证文件名（MITNC-1.1，跟随安装包与便携包共同分发）。
const MITNC_LICENSE_FILE: &str = "LICENSE";
/// 核心主程序开源许可证文件名（GPL-3.0-only，跟随安装包与便携包共同分发）。
const LICENSE_FILE: &str = "LICENSE.txt";
/// 第三方许可声明文件名（跟随安装包与便携包共同分发）。
const THIRD_PARTY_NOTICES_FILE: &str = "THIRD_PARTY_NOTICES.md";
/// 隐私政策文件名（跟随安装包与便携包共同分发）。
const PRIVACY_FILE: &str = "PRIVACY.md";

/// 定位 Inno Setup 编译器：优先 PATH，其次常见安装目录。
fn find_iscc() -> Result<String> {
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let candidate = dir.join("ISCC.exe");
            if candidate.is_file() {
                return Ok(candidate.to_string_lossy().to_string());
            }
        }
    }
    for candidate in [
        r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        r"C:\Program Files\Inno Setup 6\ISCC.exe",
        r"C:\Program Files\Inno Setup 7\ISCC.exe",
    ] {
        if Path::new(candidate).is_file() {
            return Ok(candidate.to_string());
        }
    }
    anyhow::bail!("未找到 Inno Setup 编译器 ISCC.exe，请安装 Inno Setup 6 并加入 PATH")
}

/// 打包便携版本。
async fn package_portable_variant(target: BuildTarget, version: &str) -> Result<()> {
    let target_dir = Path::new("target");
    let zip_name = windows_portable_filename(version, target.arch);

    let exe_path = find_release_exe(target_dir, target.arch, APP_EXE_NAME)?;
    let daemon_path = find_release_exe(target_dir, target.arch, DAEMON_EXE_NAME)?;
    let cli_path = find_release_exe(target_dir, target.arch, CLI_EXE_NAME)?;
    println!(
        "📦 打包便携版 -> 架构: {} => {}",
        target.arch.display(),
        zip_name
    );
    create_portable_zip_at(&PortableZipInputs {
        exe_path: &exe_path,
        daemon_path: &daemon_path,
        cli_path: &cli_path,
        mitnc_license_path: Path::new(MITNC_LICENSE_FILE),
        license_path: Path::new(LICENSE_FILE),
        notices_path: Path::new(THIRD_PARTY_NOTICES_FILE),
        privacy_path: Path::new(PRIVACY_FILE),
        icon_dir: Path::new("app/icons"),
        locale_dir: Path::new("crates/hare-core/locales"),
        zip_path: Path::new(&zip_name),
        arch: target.arch,
    })?;
    println!("✅ 便携版打包完成: {}", zip_name);

    Ok(())
}

/// 在指定架构的 `release` 目录中精确查找目标可执行文件。
///
/// 参数：`target_dir` 为 Cargo target 根目录；`arch` 为目标架构；`expected_exe_name` 为精确文件名。
/// 返回：命中时返回可执行文件完整路径；目录不存在或缺少该文件时返回错误并列出已有 `.exe`。
fn find_release_exe(
    target_dir: &Path,
    arch: TargetArch,
    expected_exe_name: &str,
) -> Result<PathBuf> {
    let release_dir = target_dir.join(arch.triple()).join("release");

    if !release_dir.exists() {
        anyhow::bail!(
            "未找到 {} ({}) 的构建目录 {:?}",
            arch.triple(),
            arch.display(),
            release_dir
        );
    }

    // release 目录同时存在 hare-gpui.exe、hare-fs-daemon.exe 与 hare.exe，
    // 必须按精确文件名挑选，避免按目录枚举顺序误选其它二进制。
    let exe_names: Vec<String> = fs::read_dir(&release_dir)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("exe"))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();

    let found_exe = pick_portable_exe(&exe_names, expected_exe_name)
        .map(|name| release_dir.join(name))
        .with_context(|| {
            format!(
                "未找到 {} ({}) 的可执行文件 {}，release 目录内 exe 列表: {:?}",
                arch.triple(),
                arch.display(),
                expected_exe_name,
                exe_names
            )
        })?;

    Ok(found_exe)
}

/// 从 release 目录的 exe 文件名中精确选出指定可执行文件。
fn pick_portable_exe<'a>(exe_names: &'a [String], app_exe_name: &str) -> Option<&'a String> {
    exe_names.iter().find(|name| name.as_str() == app_exe_name)
}

/// 将单个文件流式写入便携版 ZIP 归档的指定相对路径。
///
/// 参数：`zip` 为目标 ZIP 写入器；`src_path` 为源文件路径；`zip_name` 为归档内目标路径；`options` 为压缩选项。
/// 返回：写入成功返回 `Ok(())`，打开或复制失败返回错误。
fn add_file_to_zip(
    zip: &mut ZipWriter<fs::File>,
    src_path: &Path,
    zip_name: &str,
    options: &FileOptions<()>,
) -> Result<()> {
    zip.start_file(zip_name, *options)?;
    let mut file = fs::File::open(src_path)
        .with_context(|| format!("打开待打包文件失败: {}", src_path.display()))?;
    std::io::copy(&mut file, zip).with_context(|| format!("写入 ZIP 条目失败: {zip_name}"))?;
    Ok(())
}

/// 便携版 ZIP 打包输入路径集合。
struct PortableZipInputs<'a> {
    exe_path: &'a Path,
    daemon_path: &'a Path,
    cli_path: &'a Path,
    mitnc_license_path: &'a Path,
    license_path: &'a Path,
    notices_path: &'a Path,
    privacy_path: &'a Path,
    icon_dir: &'a Path,
    locale_dir: &'a Path,
    zip_path: &'a Path,
    arch: TargetArch,
}

/// 创建便携版 ZIP 包，写入主程序、索引守护进程、便携 CLI、许可与隐私文档以及图标/语言资源目录。
///
/// 参数：`inputs` 指定各类二进制、许可/隐私文档、运行时资源目录及输出 ZIP 路径。
/// 返回：归档写入并刷盘成功返回 `Ok(())`；缺少必需文档/资源目录或 I/O 失败时返回错误。
fn create_portable_zip_at(inputs: &PortableZipInputs<'_>) -> Result<()> {
    anyhow::ensure!(
        inputs.mitnc_license_path.is_file(),
        "缺少整仓许可证文件 {}",
        inputs.mitnc_license_path.display()
    );
    anyhow::ensure!(
        inputs.license_path.is_file(),
        "缺少开源许可证文件 {}",
        inputs.license_path.display()
    );
    anyhow::ensure!(
        inputs.notices_path.is_file(),
        "缺少第三方许可声明文件 {}",
        inputs.notices_path.display()
    );
    anyhow::ensure!(
        inputs.privacy_path.is_file(),
        "缺少隐私政策文件 {}",
        inputs.privacy_path.display()
    );
    anyhow::ensure!(
        inputs.icon_dir.is_dir(),
        "缺少运行时图标目录 {}",
        inputs.icon_dir.display()
    );
    anyhow::ensure!(
        inputs.locale_dir.is_dir(),
        "缺少运行时语言包目录 {}",
        inputs.locale_dir.display()
    );

    let file = fs::File::create(inputs.zip_path)?;
    let mut zip = ZipWriter::new(file);
    let options = FileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    // 便携包主程序统一命名为 Hare_{arch}.exe，便于区分架构。
    let exe_name = format!("Hare_{}.exe", inputs.arch.label());
    add_file_to_zip(&mut zip, inputs.exe_path, &exe_name, &options)?;

    // 守护进程必须保持原名与主程序同目录存放，供 service_ops 同级定位。
    add_file_to_zip(&mut zip, inputs.daemon_path, DAEMON_EXE_NAME, &options)?;

    // 便携版 CLI 与主程序同目录存放，自动读取同目录下的 cli-token.json。
    add_file_to_zip(&mut zip, inputs.cli_path, CLI_EXE_NAME, &options)?;

    // 随二进制发行包附带 MITNC-1.1 / GPL-3.0 许可证、第三方依赖版权声明与隐私政策（与安装包、Linux tar.gz 一致）。
    add_file_to_zip(
        &mut zip,
        inputs.mitnc_license_path,
        MITNC_LICENSE_FILE,
        &options,
    )?;
    add_file_to_zip(&mut zip, inputs.license_path, LICENSE_FILE, &options)?;
    add_file_to_zip(
        &mut zip,
        inputs.notices_path,
        THIRD_PARTY_NOTICES_FILE,
        &options,
    )?;
    add_file_to_zip(&mut zip, inputs.privacy_path, PRIVACY_FILE, &options)?;

    add_directory_to_zip(&mut zip, inputs.icon_dir, "icons", &options)?;
    add_directory_to_zip(&mut zip, inputs.locale_dir, "locales", &options)?;

    zip.finish()?;
    Ok(())
}

/// 将目录递归添加到 ZIP。
fn add_directory_to_zip(
    zip: &mut ZipWriter<fs::File>,
    dir_path: &Path,
    zip_dir_name: &str,
    options: &FileOptions<()>,
) -> Result<()> {
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let path = entry.path();
        let name = path.file_name().unwrap().to_str().unwrap();
        let zip_path = format!("{}/{}", zip_dir_name, name);

        if path.is_file() {
            zip.start_file(&zip_path, *options)?;
            let mut file = fs::File::open(&path)?;
            std::io::copy(&mut file, zip)?;
        } else if path.is_dir() {
            add_directory_to_zip(zip, &path, &zip_path, options)?;
        }
    }
    Ok(())
}

/// 清理构建产物。
fn clean_build_artifacts() -> Result<()> {
    let target_dir = Path::new("target");
    if target_dir.exists() {
        fs::remove_dir_all(target_dir).context("删除 target 目录失败")?;
        println!("🧹 已清理 {}", target_dir.display());
    }

    for entry in fs::read_dir(env::current_dir()?)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_artifact = name.starts_with("Hare-")
            && (name.ends_with(".exe") || name.ends_with(".zip") || name.ends_with(".tar.gz"));
        if is_artifact {
            fs::remove_file(entry.path()).context(format!("删除 {name} 失败"))?;
            println!("🧹 已清理 {name}");
        }
    }

    Ok(())
}

/// 从 Cargo workspace 读取应用版本号。
fn get_app_version() -> Result<String> {
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()
        .context("执行 cargo metadata 失败")?;
    anyhow::ensure!(
        output.status.success(),
        "cargo metadata 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("解析 cargo metadata 失败")?;
    let version = metadata["packages"]
        .as_array()
        .and_then(|packages| {
            packages
                .iter()
                .find(|package| package["name"] == "hare-gpui")
        })
        .and_then(|package| package["version"].as_str())
        .context("cargo metadata 中缺少 hare-gpui 版本号")?;
    Ok(version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_portable_exe_从混合目录中精确选中应用() {
        let names = vec!["hare.exe".to_string(), "hare-gpui.exe".to_string()];
        let picked = pick_portable_exe(&names, APP_EXE_NAME).expect("应找到应用 exe");
        assert_eq!(picked.as_str(), "hare-gpui.exe");
    }

    #[test]
    fn pick_portable_exe_应用缺失时返回_none() {
        let names = vec!["hare.exe".to_string()];
        assert!(pick_portable_exe(&names, APP_EXE_NAME).is_none());
    }

    #[test]
    fn pick_portable_exe_ignores_daemon_and_cli_binaries() {
        let names = vec![
            "hare.exe".to_string(),
            "hare-fs-daemon.exe".to_string(),
            "hare-gpui.exe".to_string(),
        ];
        assert_eq!(
            pick_portable_exe(&names, APP_EXE_NAME).map(String::as_str),
            Some("hare-gpui.exe")
        );
        assert_eq!(
            pick_portable_exe(&names, DAEMON_EXE_NAME).map(String::as_str),
            Some("hare-fs-daemon.exe")
        );
        assert_eq!(
            pick_portable_exe(&names, CLI_EXE_NAME).map(String::as_str),
            Some("hare.exe")
        );
    }

    #[test]
    fn cli_parses_split_build_and_pack_subcommands() {
        let build_bin =
            Cli::try_parse_from(["xtask", "build-binaries", "--arch", "arm64", "--portable"])
                .expect("parse build-binaries");
        assert!(matches!(
            build_bin.command,
            Commands::BuildBinaries {
                arch: Architecture::Arm64,
                portable: true
            }
        ));

        let pack_inst = Cli::try_parse_from(["xtask", "pack-installer", "--arch", "x64"])
            .expect("parse pack-installer");
        assert!(matches!(
            pack_inst.command,
            Commands::PackInstaller {
                arch: Architecture::X64
            }
        ));

        let pack_port =
            Cli::try_parse_from(["xtask", "pack-portable"]).expect("parse pack-portable");
        assert!(matches!(
            pack_port.command,
            Commands::PackPortable {
                arch: Architecture::All
            }
        ));
    }

    #[test]
    fn create_portable_zip_at_bundles_app_daemon_legal_docs_icons_and_locales() {
        let temp_root = env::temp_dir().join(format!(
            "hare-xtask-portable-zip-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_root);
        fs::create_dir_all(temp_root.join("icons")).expect("create icons dir");
        fs::create_dir_all(temp_root.join("locales")).expect("create locales dir");

        let app_exe = temp_root.join(APP_EXE_NAME);
        let daemon_exe = temp_root.join(DAEMON_EXE_NAME);
        let cli_exe = temp_root.join(CLI_EXE_NAME);
        let mitnc_license = temp_root.join(MITNC_LICENSE_FILE);
        let license = temp_root.join(LICENSE_FILE);
        let notices = temp_root.join(THIRD_PARTY_NOTICES_FILE);
        let privacy = temp_root.join(PRIVACY_FILE);
        let icons_dir = temp_root.join("icons");
        let locales_dir = temp_root.join("locales");
        fs::write(&app_exe, b"app").expect("write app exe");
        fs::write(&daemon_exe, b"daemon").expect("write daemon exe");
        fs::write(&cli_exe, b"cli").expect("write cli exe");
        fs::write(&mitnc_license, b"MITNC-1.1").expect("write mitnc license");
        fs::write(&license, b"GPL-3.0").expect("write license");
        fs::write(&notices, b"MIT notice").expect("write notices");
        fs::write(&privacy, b"privacy").expect("write privacy");
        fs::write(icons_dir.join("icon.ico"), b"ico").expect("write icon");
        fs::write(locales_dir.join("en.json"), b"{}").expect("write locale");

        let zip_path = temp_root.join("Hare-0.1.0-windows-x64-portable.zip");
        create_portable_zip_at(&PortableZipInputs {
            exe_path: &app_exe,
            daemon_path: &daemon_exe,
            cli_path: &cli_exe,
            mitnc_license_path: &mitnc_license,
            license_path: &license,
            notices_path: &notices,
            privacy_path: &privacy,
            icon_dir: &icons_dir,
            locale_dir: &locales_dir,
            zip_path: &zip_path,
            arch: TargetArch::X86_64,
        })
        .expect("create portable zip");

        let file = fs::File::open(&zip_path).expect("open created zip");
        let mut archive = zip::ZipArchive::new(file).expect("read zip archive");
        let names: Vec<String> = (0..archive.len())
            .map(|i| {
                archive
                    .by_index(i)
                    .expect("zip entry")
                    .name()
                    .expect("zip entry name")
                    .into_owned()
            })
            .collect();

        assert!(names.contains(&"Hare_x64.exe".to_string()), "{names:?}");
        assert!(
            names.contains(&"hare-fs-daemon.exe".to_string()),
            "{names:?}"
        );
        assert!(names.contains(&"hare.exe".to_string()), "{names:?}");
        assert!(names.contains(&"LICENSE".to_string()), "{names:?}");
        assert!(names.contains(&"LICENSE.txt".to_string()), "{names:?}");
        assert!(
            names.contains(&"THIRD_PARTY_NOTICES.md".to_string()),
            "{names:?}"
        );
        assert!(names.contains(&"PRIVACY.md".to_string()), "{names:?}");
        assert!(names.contains(&"icons/icon.ico".to_string()), "{names:?}");
        assert!(names.contains(&"locales/en.json".to_string()), "{names:?}");

        // 缺少必需文档或资源目录时应立即失败，不能静默生成缺件便携包。
        let missing = temp_root.join("missing");
        assert!(
            create_portable_zip_at(&PortableZipInputs {
                exe_path: &app_exe,
                daemon_path: &daemon_exe,
                cli_path: &cli_exe,
                mitnc_license_path: &missing,
                license_path: &license,
                notices_path: &notices,
                privacy_path: &privacy,
                icon_dir: &icons_dir,
                locale_dir: &locales_dir,
                zip_path: &zip_path,
                arch: TargetArch::X86_64,
            })
            .is_err()
        );
        assert!(
            create_portable_zip_at(&PortableZipInputs {
                exe_path: &app_exe,
                daemon_path: &daemon_exe,
                cli_path: &cli_exe,
                mitnc_license_path: &mitnc_license,
                license_path: &missing,
                notices_path: &notices,
                privacy_path: &privacy,
                icon_dir: &icons_dir,
                locale_dir: &locales_dir,
                zip_path: &zip_path,
                arch: TargetArch::X86_64,
            })
            .is_err()
        );
        assert!(
            create_portable_zip_at(&PortableZipInputs {
                exe_path: &app_exe,
                daemon_path: &daemon_exe,
                cli_path: &cli_exe,
                mitnc_license_path: &mitnc_license,
                license_path: &license,
                notices_path: &notices,
                privacy_path: &privacy,
                icon_dir: &missing,
                locale_dir: &locales_dir,
                zip_path: &zip_path,
                arch: TargetArch::X86_64,
            })
            .is_err()
        );

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn release_artifact_filenames_follow_unified_convention() {
        assert_eq!(
            windows_installer_filename("0.1.2", TargetArch::X86_64),
            "Hare-0.1.2-windows-x64-setup.exe"
        );
        assert_eq!(
            windows_installer_filename("0.1.2", TargetArch::AArch64),
            "Hare-0.1.2-windows-arm64-setup.exe"
        );
        assert_eq!(
            windows_portable_filename("0.1.2", TargetArch::X86_64),
            "Hare-0.1.2-windows-x64-portable.zip"
        );
        assert_eq!(
            windows_portable_filename("0.1.2", TargetArch::AArch64),
            "Hare-0.1.2-windows-arm64-portable.zip"
        );
    }

    #[test]
    fn installer_script_guards_optional_tasks_against_silent_upgrade_uninstall() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask parent should be repo root");
        let iss = fs::read_to_string(repo_root.join("installer").join("hare.iss"))
            .expect("read installer/hare.iss");

        let filesearch_task = iss
            .lines()
            .find(|line| {
                line.trim_start()
                    .starts_with(r#"Name: "filesearchservice""#)
            })
            .expect("filesearchservice task entry must exist");
        assert!(
            !filesearch_task.to_ascii_lowercase().contains("checkedonce"),
            "filesearchservice 不得携带 checkedonce，否则静默升级会自动反选并卸载服务"
        );

        let path_task = iss
            .lines()
            .find(|line| line.trim_start().starts_with(r#"Name: "addtopath""#))
            .expect("addtopath task entry must exist");
        assert!(
            !path_task.to_ascii_lowercase().contains("checkedonce"),
            "addtopath 不得携带 checkedonce，否则静默升级会自动反选并移除系统 PATH"
        );

        let uninstall_run = iss
            .lines()
            .find(|line| {
                line.contains("uninstall --only-if-owner=installer --silent")
                    && line.contains("Tasks: not filesearchservice")
            })
            .expect("installer conditional uninstall entry must exist");
        assert!(
            uninstall_run.contains("Check: CanDisableOptionalFeatures"),
            "安装阶段条件卸载服务必须受 CanDisableOptionalFeatures 守卫保护，避免静默自动更新误卸载"
        );

        assert!(
            !iss.contains("StopFileSearchService"),
            "PrepareToInstall 不应无条件停服，服务停启与原地替换应由 hare-fs-daemon install 单一权威处理"
        );
    }
}
