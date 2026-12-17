//! `hare-fs-daemon` 命令行参数解析与运行模式调度器。
//!
//! 支持无子命令直接由 Windows SCM 启动服务调度循环，或通过 `install`、`uninstall`、
//! `status` 与 `run --console` 执行特权服务运维与控制台调试运行。

use clap::{Parser, Subcommand, ValueEnum};
use filesearch_winfs::ServiceOwner;

/// CLI 解析专用的服务所有者枚举，映射到核心单一权威枚举 [`ServiceOwner`]。
///
/// 仅限 `cli` 模块解析 `--owner` 与 `--only-if-owner` 参数使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum OwnerArg {
    /// 安装包托管的所有者标识（`"installer"`）。
    Installer,
    /// 便携版按需提权安装的所有者标识（`"portable"`）。
    Portable,
}

impl From<OwnerArg> for ServiceOwner {
    fn from(arg: OwnerArg) -> Self {
        match arg {
            OwnerArg::Installer => ServiceOwner::Installer,
            OwnerArg::Portable => ServiceOwner::Portable,
        }
    }
}

/// Hare 特权文件系统索引守护进程命令行入口结构。
///
/// 仅限 [`run`] 函数解析进程参数使用；无子命令调用时默认进入 Windows 服务控制分发器。
#[derive(Debug, Parser)]
#[command(
    name = "hare-fs-daemon",
    version,
    about = "Hare privileged NTFS file search indexing daemon",
    long_about = None
)]
pub(crate) struct Cli {
    /// 可选运维或运行子命令；缺省时作为 Windows SCM 服务进程启动。
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// `hare-fs-daemon` 支持的子命令集合。
///
/// 覆盖特权服务安装、按所有者过滤卸载、只读状态查询及前后台运行模式。
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// 复制守护进程至受保护的 Program Files 目录并注册/启动 `HareFileSearch` 服务（需管理员权限）。
    Install {
        /// 声明服务所有权归属方（`installer` 或 `portable`）。
        #[arg(long, value_enum)]
        owner: OwnerArg,
        /// 静默模式：不向标准输出打印提示信息。
        #[arg(long)]
        silent: bool,
        /// 允许低版本强制覆盖已安装的更高版本（跳过防静默降级检查）。
        #[arg(long)]
        force: bool,
    },
    /// 停止并删除 `HareFileSearch` 服务及受保护目录（需管理员权限，或配合 `--interactive` 提权）。
    Uninstall {
        /// 仅当已登记 `service.json` 的 `installed_by` 与该值一致时才执行卸载。
        #[arg(long, value_enum)]
        only_if_owner: Option<OwnerArg>,
        /// 静默卸载模式（与 `--interactive` 互斥）。
        #[arg(long, conflicts_with = "interactive")]
        silent: bool,
        /// 交互式卸载模式：若当前未提权则触发 UAC 自提权继续完成卸载（与 `--silent` 互斥）。
        #[arg(long, conflicts_with = "silent")]
        interactive: bool,
    },
    /// 查询 `HareFileSearch` 服务运行状态与 `service.json` 所有权摘要（无需管理员权限）。
    Status,
    /// 启动索引与命名管道服务端（默认控制台模式，可通过 Ctrl+C 优雅停止）。
    Run {
        /// 在前景控制台运行并响应 Ctrl+C 停机信号。
        #[arg(long, conflicts_with = "service")]
        console: bool,
        /// 由 Windows 服务控制管理器调起的隐藏标志；日常无需手动传递。
        #[arg(long, hide = true, conflicts_with = "console")]
        service: bool,
    },
}

/// 解析命令行参数并分发执行对应守护进程生命周期分支。
pub(crate) fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    dispatch(cli)
}

/// 根据已解析的 [`Cli`] 分支执行对应服务操作或运行模式。
fn dispatch(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        None => run_service_mode(),
        Some(Command::Install {
            owner,
            silent,
            force,
        }) => install_service(owner.into(), silent, force),
        Some(Command::Uninstall {
            only_if_owner,
            silent,
            interactive,
        }) => uninstall_service(only_if_owner.map(Into::into), silent, interactive),
        Some(Command::Status) => query_status(),
        Some(Command::Run { service, .. }) => {
            if service {
                run_service_mode()
            } else {
                run_console_mode()
            }
        }
    }
}

#[cfg(windows)]
fn install_service(owner: ServiceOwner, silent: bool, force: bool) -> anyhow::Result<()> {
    crate::service::install(owner, silent, force)
}

#[cfg(not(windows))]
fn install_service(_owner: ServiceOwner, _silent: bool, _force: bool) -> anyhow::Result<()> {
    anyhow::bail!("hare-fs-daemon requires Windows")
}

#[cfg(windows)]
fn uninstall_service(
    only_if_owner: Option<ServiceOwner>,
    silent: bool,
    interactive: bool,
) -> anyhow::Result<()> {
    crate::service::uninstall(only_if_owner, silent, interactive)
}

#[cfg(not(windows))]
fn uninstall_service(
    _only_if_owner: Option<ServiceOwner>,
    _silent: bool,
    _interactive: bool,
) -> anyhow::Result<()> {
    anyhow::bail!("hare-fs-daemon requires Windows")
}

#[cfg(windows)]
fn query_status() -> anyhow::Result<()> {
    crate::service::status()
}

#[cfg(not(windows))]
fn query_status() -> anyhow::Result<()> {
    anyhow::bail!("hare-fs-daemon requires Windows")
}

#[cfg(windows)]
fn run_service_mode() -> anyhow::Result<()> {
    crate::service::run()
}

#[cfg(not(windows))]
fn run_service_mode() -> anyhow::Result<()> {
    anyhow::bail!("hare-fs-daemon requires Windows")
}

/// 前景控制台模式运行入口：初始化 stderr 日志、启动多卷索引引擎与命名管道服务，并在 Ctrl+C 后优雅收尾。
#[cfg(windows)]
fn run_console_mode() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    if !filesearch_winfs::is_elevated() {
        tracing::warn!(
            "hare-fs-daemon is not elevated; raw NTFS volume and USN journal access may fail"
        );
    }

    let engine = crate::supervisor::start_engine()?;
    tracing::info!(
        volumes = engine.volumes.current().len(),
        "indexing volumes in console mode; press Ctrl+C to stop"
    );

    let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let result = crate::server::PipeServer::run(engine.volumes.clone(), stop_rx, true, || {});

    engine.shutdown();
    result
}

#[cfg(not(windows))]
fn run_console_mode() -> anyhow::Result<()> {
    anyhow::bail!("hare-fs-daemon requires Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_empty_argv_as_scm_default_entry() {
        let cli = Cli::try_parse_from(["hare-fs-daemon"]).expect("empty args parse");
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_install_subcommand_flags() {
        let cli = Cli::try_parse_from([
            "hare-fs-daemon",
            "install",
            "--owner=installer",
            "--silent",
            "--force",
        ])
        .expect("parse install");
        match cli.command {
            Some(Command::Install {
                owner,
                silent,
                force,
            }) => {
                assert_eq!(owner, OwnerArg::Installer);
                assert!(silent);
                assert!(force);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let portable = Cli::try_parse_from(["hare-fs-daemon", "install", "--owner", "portable"])
            .expect("parse install portable");
        match portable.command {
            Some(Command::Install {
                owner,
                silent,
                force,
            }) => {
                assert_eq!(owner, OwnerArg::Portable);
                assert!(!silent);
                assert!(!force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_uninstall_status_and_run_console() {
        let u1 = Cli::try_parse_from([
            "hare-fs-daemon",
            "uninstall",
            "--only-if-owner=installer",
            "--silent",
        ])
        .expect("parse uninstall silent");
        match u1.command {
            Some(Command::Uninstall {
                only_if_owner,
                silent,
                interactive,
            }) => {
                assert_eq!(only_if_owner, Some(OwnerArg::Installer));
                assert!(silent);
                assert!(!interactive);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // --silent 与 --interactive 互斥
        assert!(
            Cli::try_parse_from(["hare-fs-daemon", "uninstall", "--silent", "--interactive"])
                .is_err()
        );

        let st = Cli::try_parse_from(["hare-fs-daemon", "status"]).expect("parse status");
        assert!(matches!(st.command, Some(Command::Status)));

        let rc = Cli::try_parse_from(["hare-fs-daemon", "run", "--console"]).expect("parse run");
        assert!(matches!(
            rc.command,
            Some(Command::Run {
                console: true,
                service: false
            })
        ));
    }
}
