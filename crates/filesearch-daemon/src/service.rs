// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! Windows 服务控制管理器（SCM）生命周期与特权安装/卸载集成。
//!
//! 职责边界：
//! - `install`：校验提权与降级保护后，将当前可执行文件复制到 `<KnownProgramFiles>\Hare\FileSearch\hare-fs-daemon.exe`，
//!   加固 `<KnownProgramData>\Hare\FileSearch\` 目录并写入 `service.json`，按需登记便携版 HKLM 卸载项，最后注册并启动 `HareFileSearch` 服务；
//! - `uninstall`：校验提权（交互模式支持 UAC 自提权）与 `--only-if-owner` 归属过滤后，停止并删除服务、移除注册表项与程序/数据目录；
//! - `status`：非特权只读查询 SCM 状态与 `service.json` 元数据；
//! - `run`：Windows SCM 服务分发器入口，在管道服务端就绪后上报 `Running`，停机时收尾多卷监管器并在 3 秒硬预算内刷写脏快照。

use std::ffi::OsString;
use std::io::Write;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use filesearch_core::proto::PROTOCOL_VERSION;
use filesearch_winfs::{SERVICE_DISPLAY_NAME, SERVICE_NAME, ServiceOwner};
use parking_lot::{Condvar, Mutex};
use tokio::sync::watch;
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::service_dispatcher;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::server::PipeServer;
use crate::service_meta::{
    self, ServiceMeta, read_service_meta_at, remove_portable_uninstall_entry, service_meta_path,
    write_portable_uninstall_entry, write_service_meta_at,
};
use crate::supervisor;

/// Windows 服务描述文本（展示于 `services.msc`）。
const DESCRIPTION: &str =
    "Indexes fixed NTFS volumes (MFT + USN journal) for instant Hare file search.";
/// 独立进程型 Win32 服务类型。
const SERVICE_TYPE: ServiceType = ServiceType::OWN_PROCESS;
/// 启动/停机过程中向 SCM 发送进度心跳的周期（2 秒）。
const PENDING_HEARTBEAT: Duration = Duration::from_secs(2);
/// SCM Pending 状态等待提示时长（至少两倍心跳，防止慢盘误判超时）。
const PENDING_WAIT_HINT: Duration = Duration::from_secs(4);
/// Win32 文件重解析点属性掩码（`FILE_ATTRIBUTE_REPARSE_POINT`）。
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// Win32 错误码：服务不存在（用于幂等卸载/查询）。
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
/// Win32 错误码：服务已在运行（用于幂等启动）。
const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
/// Win32 错误码：文件不存在（`ERROR_FILE_NOT_FOUND`）。
const ERROR_FILE_NOT_FOUND_WIN: u32 = 2;
/// Win32 错误码：路径不存在（`ERROR_PATH_NOT_FOUND`）。
const ERROR_PATH_NOT_FOUND_WIN: u32 = 3;

/// 判断 [`filesearch_winfs::WinfsError`] 是否表示文件或目录尚不存在。
fn is_winfs_not_found(err: &filesearch_winfs::WinfsError) -> bool {
    matches!(
        err.win32_code(),
        Some(ERROR_FILE_NOT_FOUND_WIN | ERROR_PATH_NOT_FOUND_WIN)
    )
}

/// 仅当服务已在 SCM 注册且 `data_dir` 与 `service.json` 均归属 `LocalSystem`/`Administrators` 时，
/// 才读取并信任既有 `service.json` 元数据（供 `install` 降级保护判断，防止普通用户预建恶意 `service.json` 阻断安装）。
///
/// 参数：
/// - `service_exists`：SCM 中是否已存在 `HareFileSearch` 服务；
/// - `data_dir`：受保护数据目录路径；
/// - `meta_path`：`service.json` 路径；
/// - `force`：是否允许忽略损坏或无法校验的元数据；
/// - `verify_owner`：校验路径是否归属特权账户的回调。
///
/// 返回：可信既有元数据（缺失、服务未注册或非特权属主时返回 `Ok(None)`）。
fn load_trusted_service_meta_for_install<F>(
    service_exists: bool,
    data_dir: &Path,
    meta_path: &Path,
    force: bool,
    mut verify_owner: F,
) -> Result<Option<ServiceMeta>>
where
    F: FnMut(&Path) -> std::result::Result<bool, filesearch_winfs::WinfsError>,
{
    if !service_exists {
        if meta_path.exists() {
            tracing::warn!(
                path = %meta_path.display(),
                "ignoring pre-existing service.json because HareFileSearch is not registered in SCM"
            );
        }
        return Ok(None);
    }

    for (label, path) in [("data_dir", data_dir), ("service.json", meta_path)] {
        match verify_owner(path) {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    target = label,
                    path = %path.display(),
                    "ignoring untrusted service.json not owned by LocalSystem or Administrators"
                );
                return Ok(None);
            }
            Err(e) if is_winfs_not_found(&e) => return Ok(None),
            Err(e) if force => {
                tracing::warn!(
                    target = label,
                    path = %path.display(),
                    error = %e,
                    "ignoring service.json owner check failure because --force was set"
                );
                return Ok(None);
            }
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("verifying owner of {}", path.display()));
            }
        }
    }

    match read_service_meta_at(meta_path) {
        Ok(meta) => Ok(meta),
        Err(e) if force => {
            tracing::warn!(error = %e, "ignoring unreadable service.json because --force was set");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// 对原子改名替换操作执行瞬时锁冲突重试（可注入底层改名回调以支持单元测试）。
///
/// 参数：`from` 为暂存文件路径；`to` 为目标路径；`max_retries` 为最大额外重试次数；
/// `retry_delay` 为每次重试间隔；`rename_fn` 为底层改名操作。
/// 返回：成功返回 `Ok(())`；非瞬时错误或重试耗尽返回最后一次 `std::io::Error`。
fn rename_with_transient_retry_with<M>(
    from: &Path,
    to: &Path,
    max_retries: usize,
    retry_delay: Duration,
    mut rename_fn: M,
) -> std::io::Result<()>
where
    M: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    for attempt in 0..=max_retries {
        match rename_fn(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if is_transient_lock_error(&e) && attempt < max_retries => {
                if !retry_delay.is_zero() {
                    std::thread::sleep(retry_delay);
                }
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("retry loop always returns before exiting")
}

/// 构造向 SCM 注册服务时使用的 [`ServiceInfo`]（无子命令参数启动直接进入 [`run`]）。
///
/// 参数：`exe` 为已复制至受保护 `ProgramFiles` 目录的 `hare-fs-daemon.exe` 绝对路径。
fn service_info(exe: &Path) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: SERVICE_TYPE,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: vec![],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    }
}

/// 构造待安装二进制的暂存文件名（同目录下 `.exe.new`，先写后原子替换）。
fn staged_path(installed: &Path) -> PathBuf {
    installed.with_extension("exe.new")
}

/// 构造自卸载场景下正在运行中可执行文件的退避改名路径（同目录下 `.exe.old`）。
fn retired_path(installed: &Path) -> PathBuf {
    installed.with_extension("exe.old")
}

/// 判断两个路径是否指向同一个已存在的磁盘文件。
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// 检查路径自身（若存在）是否为普通真实目录，拒绝任何重解析点/符号链接/目录联接。
fn ensure_real_dir_if_exists(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                bail!(
                    "refusing to operate on non-directory or reparse point: {}",
                    path.display()
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspecting path {}", path.display())),
    }
}

/// 默认卸载文件删除重试次数（15 次 × 100 ms ≈ 1.5 秒，平滑等待已停机服务进程释放可执行文件映射）。
const REMOVE_MAX_RETRIES: usize = 15;
/// 默认卸载文件删除重试间隔。
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(100);

/// 卸载阶段移除受保护二进制文件的结果状态，仅限 `service.rs` 内部清理流程使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoveOutcome {
    /// 目标文件已立即删除（或原本就不存在），可直接清理所在空目录。
    Removed,
    /// 目标文件在重试预算内仍被占用，已改名退避为 `.exe.old` 并登记重启延迟删除。
    Deferred,
}

/// 校验 `target` 位于 `root` 之下且 `root` 到 `target` 之间所有已存在的组件均不含 `..` 或重解析点。
///
/// 参数：
/// - `root`：受信任的基路径（如 `<KnownProgramData>` 或 `<KnownProgramFiles>`）；
/// - `target`：待读取或清理的子路径（可以是目录或文件，如 `FileSearch` 或 `service.json`）。
///
/// 若 `target` 含父目录遍历、脱离 `root`、经过重解析点/符号链接/目录联接或中间组件不是目录，返回错误。
pub(crate) fn ensure_ancestors_no_reparse_if_exists(root: &Path, target: &Path) -> Result<()> {
    if target
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!(
            "refusing parent directory traversal in {}",
            target.display()
        );
    }
    let rel = target.strip_prefix(root).with_context(|| {
        format!(
            "refusing path {} outside trusted root {}",
            target.display(),
            root.display()
        )
    })?;

    let mut cur = root.to_path_buf();
    let mut components = rel.components().peekable();
    while let Some(comp) = components.next() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                let meta = match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("inspecting path {}", cur.display()));
                    }
                };
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    bail!(
                        "refusing to traverse or modify reparse point: {}",
                        cur.display()
                    );
                }
                if components.peek().is_some() && !meta.is_dir() {
                    bail!(
                        "refusing non-directory intermediate path component: {}",
                        cur.display()
                    );
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("refusing unsafe path component in {}", target.display());
            }
        }
    }
    Ok(())
}

/// 从 `<KnownRoot>\Hare\FileSearch` 解析受信任的上级基路径（`<KnownRoot>`）。
pub(crate) fn trusted_known_base(leaf_root: &Path) -> Result<&Path> {
    leaf_root
        .parent()
        .and_then(Path::parent)
        .with_context(|| format!("resolving trusted parent root for {}", leaf_root.display()))
}

/// 判断删除错误是否属于进程正在退出的瞬时锁/共享冲突。
fn is_transient_lock_error(err: &std::io::Error) -> bool {
    const ERROR_ACCESS_DENIED_WIN: i32 = 5;
    const ERROR_SHARING_VIOLATION_WIN: i32 = 32;
    const ERROR_LOCK_VIOLATION_WIN: i32 = 33;
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED_WIN | ERROR_SHARING_VIOLATION_WIN | ERROR_LOCK_VIOLATION_WIN)
        )
}

/// 将仍被占用的可执行文件退避改名为 `retired` 并通过 `defer_fn` 登记下次重启删除。
fn retire_and_defer_with<R, M, D>(
    path: &Path,
    retired: &Path,
    mut remove_fn: R,
    mut rename_fn: M,
    mut defer_fn: D,
) -> Result<RemoveOutcome>
where
    R: FnMut(&Path) -> std::io::Result<()>,
    M: FnMut(&Path, &Path) -> std::io::Result<()>,
    D: FnMut(&Path) -> Result<()>,
{
    let _ = remove_fn(retired);
    match rename_fn(path, retired) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(RemoveOutcome::Removed),
        Err(e) => return Err(e).with_context(|| format!("moving {} aside", path.display())),
    }
    defer_fn(retired)?;
    Ok(RemoveOutcome::Deferred)
}

/// 带重解析点祖先校验的卸载数据目录清理包装函数（便于单元测试直接注入假 `ProgramData` 根目录）。
fn remove_privileged_data_dir_under(root: &Path, data_dir: &Path) -> Result<()> {
    ensure_ancestors_no_reparse_if_exists(root, data_dir)?;
    remove_privileged_data_dir(data_dir)
}

/// 带瞬时锁退避重试的文件删除辅助函数；重试耗尽则改名为 `retired` 并回调 `defer_fn` 登记重启延迟删除。
fn remove_file_with_retry_or_defer_with<R, M, D>(
    path: &Path,
    retired: &Path,
    max_retries: usize,
    retry_delay: Duration,
    mut remove_fn: R,
    rename_fn: M,
    defer_fn: D,
) -> Result<RemoveOutcome>
where
    R: FnMut(&Path) -> std::io::Result<()>,
    M: FnMut(&Path, &Path) -> std::io::Result<()>,
    D: FnMut(&Path) -> Result<()>,
{
    for attempt in 0..=max_retries {
        match remove_fn(path) {
            Ok(()) => return Ok(RemoveOutcome::Removed),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RemoveOutcome::Removed);
            }
            Err(e) if is_transient_lock_error(&e) && attempt < max_retries => {
                if !retry_delay.is_zero() {
                    std::thread::sleep(retry_delay);
                }
            }
            Err(e) if is_transient_lock_error(&e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    attempts = attempt + 1,
                    "installed binary remained locked after service stop; retiring and deferring removal"
                );
                return retire_and_defer_with(path, retired, remove_fn, rename_fn, defer_fn);
            }
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }
    unreachable!("retry loop always returns before exiting")
}

/// 对 `path` 执行带瞬时锁退避重试的真实磁盘删除；重试耗尽则改名为 `retired` 并调用 `defer_fn`。
fn remove_file_with_retry_or_defer(
    path: &Path,
    retired: &Path,
    max_retries: usize,
    retry_delay: Duration,
    defer_fn: impl FnMut(&Path) -> Result<()>,
) -> Result<RemoveOutcome> {
    remove_file_with_retry_or_defer_with(
        path,
        retired,
        max_retries,
        retry_delay,
        |p| std::fs::remove_file(p),
        |from, to| std::fs::rename(from, to),
        defer_fn,
    )
}

/// 逐级校验并创建目录树，确保沿途不存在任意重解析点。
fn ensure_directory_tree_no_reparse(dir: &Path) -> Result<()> {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                bail!("refusing parent directory traversal in {}", dir.display());
            }
            Component::Normal(part) => {
                cur.push(part);
                ensure_real_dir_if_exists(&cur)?;
                if matches!(
                    std::fs::symlink_metadata(&cur),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                ) {
                    match std::fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => {
                            return Err(e).with_context(|| format!("creating {}", cur.display()));
                        }
                    }
                    ensure_real_dir_if_exists(&cur)?;
                }
            }
        }
    }
    Ok(())
}

/// 将一行面向 CLI 调用方的结果消息写入标准输出（代替 `println!`）。
fn write_stdout_line(msg: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{msg}");
    let _ = out.flush();
}

/// 安装或升级受保护的 `HareFileSearch` Windows 服务并立即启动。
///
/// 参数：
/// - `owner`：声明接管该单实例服务的所有者（`installer` 或 `portable`）；
/// - `silent`：为 `true` 时抑制标准输出提示信息（适用于安装包与后台提权调用）；
/// - `force`：为 `true` 时允许低版本覆盖高版本并忽略已损坏的 `service.json`。
pub(crate) fn install(owner: ServiceOwner, silent: bool, force: bool) -> Result<()> {
    if !filesearch_winfs::is_elevated() {
        bail!("installing Windows service requires administrator privileges");
    }

    let installed = filesearch_winfs::program_files_daemon_path()
        .context("resolving protected ProgramFiles daemon path")?;
    let install_dir = filesearch_winfs::program_files_root()
        .context("resolving protected ProgramFiles directory")?;
    let data_dir = filesearch_winfs::program_data_root()
        .context("resolving protected ProgramData directory")?;
    let data_base = trusted_known_base(&data_dir)?.to_path_buf();
    let meta_path = data_dir.join("service.json");

    // 1. 先打开 SCM 查询服务是否实际存在，再在验证路径无重解析点及特权属主后执行降级保护，
    // 避免普通用户在首次安装前预建恶意 `service.json` 造成拒绝服务。
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("opening Windows Service Control Manager (elevation required)")?;

    let access = ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START
        | ServiceAccess::STOP
        | ServiceAccess::QUERY_STATUS;

    let existing_service = match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => Some(service),
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) =>
        {
            None
        }
        Err(e) => return Err(e).context("opening existing HareFileSearch service"),
    };

    ensure_ancestors_no_reparse_if_exists(&data_base, &meta_path)?;
    let existing_meta = load_trusted_service_meta_for_install(
        existing_service.is_some(),
        &data_dir,
        &meta_path,
        force,
        filesearch_winfs::verify_path_owner_is_privileged,
    )?;
    let current_version = env!("CARGO_PKG_VERSION");
    service_meta::check_upgrade_allowed(existing_meta.as_ref(), current_version, force)?;

    // 2. 创建并加固 ProgramFiles 安装目录、ProgramData 受保护数据目录与 snapshots 子目录。
    ensure_directory_tree_no_reparse(&install_dir)?;
    filesearch_winfs::ensure_privileged_data_dir(&data_dir)
        .context("hardening privileged ProgramData directory")?;
    crate::bootstrap::ensure_daemon_snapshot_dir()
        .context("hardening privileged snapshot directory")?;

    // 3. 若当前可执行文件与安装目标不同，则停止旧实例并原子替换二进制。
    let current = std::env::current_exe().context("resolving current hare-fs-daemon.exe path")?;

    if !same_file(&current, &installed) {
        if let Some(service) = &existing_service {
            stop_and_wait(service);
        }
        if let Err(e) = copy_binary(&current, &installed) {
            if let Some(service) = &existing_service {
                let _ = start_if_stopped(service);
            }
            return Err(e);
        }
    }

    // 4. 创建或更新 SCM 服务配置。
    let info = service_info(&installed);
    let service = match existing_service {
        Some(service) => {
            service
                .change_config(&info)
                .context("updating HareFileSearch service configuration")?;
            service
        }
        None => manager
            .create_service(&info, access)
            .context("creating HareFileSearch service")?,
    };
    let _ = service.set_description(DESCRIPTION);
    let _ = set_failure_actions(&service);

    // 5. 先于启动写入所有权元数据与便携版 HKLM 卸载登记，保证状态单一权威一致。
    let meta = ServiceMeta {
        installed_by: owner,
        version: current_version.to_string(),
        protocol_version: PROTOCOL_VERSION,
    };
    write_service_meta_at(&meta_path, &meta)?;

    match owner {
        ServiceOwner::Portable => {
            write_portable_uninstall_entry(&installed, current_version)?;
        }
        ServiceOwner::Installer => {
            // 若此前由便携版注册过独立卸载项，安装版接管后同步移除，避免出现重复条目。
            remove_portable_uninstall_entry()?;
        }
    }

    // 6. 启动服务使索引立即可用。
    start_if_stopped(&service).context("starting HareFileSearch service")?;

    tracing::info!(
        owner = owner.as_str(),
        version = current_version,
        path = %installed.display(),
        "HareFileSearch service installed and started"
    );
    if !silent {
        write_stdout_line(&format!(
            "{SERVICE_NAME} v{current_version} ({}) installed at {} and started.",
            owner.as_str(),
            installed.display()
        ));
    }
    Ok(())
}

/// 将同目录暂存的 `.exe.new` 原子替换至 `to`：优先带瞬时锁退避重试直接改名覆盖，
/// 若重试耗尽仍遇文件锁，则尝试将占用中的旧 `to` 退避改名为 `.exe.old` 并登记重启删除，再将 `.exe.new` 迁入 `to`。
///
/// 若退避后迁入新文件仍失败，会尽量把 `.exe.old` 改回 `to` 恢复现场，保证原可执行文件不被破坏。
/// 参数：`to` 为目标二进制路径；`max_retries` / `retry_delay` 为直接覆盖的瞬时锁重试预算；
/// `remove_fn` / `rename_fn` / `defer_fn` 为底层删除、改名与重启延迟清理回调。
/// 返回：替换成功返回 `Ok(())`；失败返回携带上下文的错误。
fn replace_staged_binary_with<R, M, D>(
    to: &Path,
    max_retries: usize,
    retry_delay: Duration,
    mut remove_fn: R,
    mut rename_fn: M,
    mut defer_fn: D,
) -> Result<()>
where
    R: FnMut(&Path) -> std::io::Result<()>,
    M: FnMut(&Path, &Path) -> std::io::Result<()>,
    D: FnMut(&Path) -> Result<()>,
{
    let staged = staged_path(to);
    let retired = retired_path(to);
    let direct_err = match rename_with_transient_retry_with(
        &staged,
        to,
        max_retries,
        retry_delay,
        &mut rename_fn,
    ) {
        Ok(()) => return Ok(()),
        Err(e) if is_transient_lock_error(&e) => e,
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "replacing {} (is an existing hare-fs-daemon.exe still running?)",
                    to.display()
                )
            });
        }
    };

    tracing::warn!(
        path = %to.display(),
        retired = %retired.display(),
        error = %direct_err,
        "direct binary replace remained locked after retries; retiring old binary aside"
    );

    let _ = remove_fn(&retired);
    match rename_fn(to, &retired) {
        Ok(()) => {
            if let Err(move_err) = rename_fn(&staged, to) {
                if let Err(restore_err) = rename_fn(&retired, to) {
                    tracing::error!(
                        retired = %retired.display(),
                        target = %to.display(),
                        error = %restore_err,
                        "failed to restore retired binary after staged move failed"
                    );
                }
                return Err(move_err).with_context(|| {
                    format!(
                        "moving staged binary {} into {} after retiring previous binary",
                        staged.display(),
                        to.display()
                    )
                });
            }
            if let Err(defer_err) = defer_fn(&retired) {
                tracing::warn!(
                    retired = %retired.display(),
                    error = %defer_err,
                    "failed to schedule retired daemon binary for removal at reboot"
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => rename_fn(&staged, to).with_context(
            || {
                format!(
                    "moving staged binary {} into {}",
                    staged.display(),
                    to.display()
                )
            },
        ),
        Err(retire_err) => Err(retire_err).with_context(|| {
            format!(
                "replacing {} failed ({direct_err}); moving existing binary aside to {} also failed",
                to.display(),
                retired.display()
            )
        }),
    }
}

/// 将 `from` 原子复制覆盖至 `to`：先清理历史退避残留并写入同目录 `.exe.new`，
/// 再带瞬时锁退避重试替换；若旧文件持续被占用则改名为 `.exe.old` 并登记重启清理，保证失败不损毁旧二进制。
fn copy_binary(from: &Path, to: &Path) -> Result<()> {
    let dir = to
        .parent()
        .context("install path has no parent directory")?;
    ensure_directory_tree_no_reparse(dir)?;
    let _ = std::fs::remove_file(retired_path(to));
    let staged = staged_path(to);
    std::fs::copy(from, &staged)
        .with_context(|| format!("staging hare-fs-daemon.exe at {}", staged.display()))?;
    replace_staged_binary_with(
        to,
        REMOVE_MAX_RETRIES,
        REMOVE_RETRY_DELAY,
        |p| std::fs::remove_file(p),
        |src, dst| std::fs::rename(src, dst),
        |p| {
            filesearch_winfs::remove_at_reboot(p)
                .with_context(|| format!("scheduling reboot removal of {}", p.display()))
        },
    )
    .inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })
}

/// 停止并卸载 `HareFileSearch` 服务，按需检查 `--only-if-owner`，并清理登记表及双目录残留。
///
/// 参数：
/// - `only_if_owner`：若指定，仅当 `service.json` 归属于该所有者时执行卸载；
/// - `silent`：为 `true` 时不向标准输出打印文案；
/// - `interactive`：为 `true` 且当前进程未提权时，通过 UAC 自提权继续完成卸载。
pub(crate) fn uninstall(
    only_if_owner: Option<ServiceOwner>,
    silent: bool,
    interactive: bool,
) -> Result<()> {
    if !filesearch_winfs::is_elevated() {
        if interactive {
            let current =
                std::env::current_exe().context("resolving current hare-fs-daemon.exe path")?;
            let code = filesearch_winfs::run_daemon_elevated(
                &current,
                filesearch_winfs::ServiceOp::Uninstall { only_if_owner },
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            if code != 0 {
                bail!("elevated uninstall exited with code {code}");
            }
            return Ok(());
        }
        bail!("uninstalling Windows service requires administrator privileges");
    }

    let data_dir = filesearch_winfs::program_data_root()
        .context("resolving protected ProgramData directory")?;
    let data_base = trusted_known_base(&data_dir)?.to_path_buf();
    let meta_path = data_dir.join("service.json");
    let install_dir = filesearch_winfs::program_files_root()
        .context("resolving protected ProgramFiles directory")?;
    let install_base = trusted_known_base(&install_dir)?.to_path_buf();
    let installed_exe = filesearch_winfs::program_files_daemon_path()
        .context("resolving protected ProgramFiles daemon path")?;

    ensure_ancestors_no_reparse_if_exists(&data_base, &meta_path)?;
    let existing_meta = load_trusted_service_meta_for_install(
        true,
        &data_dir,
        &meta_path,
        only_if_owner.is_none(),
        filesearch_winfs::verify_path_owner_is_privileged,
    )?;

    if !service_meta::should_uninstall(existing_meta.as_ref(), only_if_owner) {
        let actual_owner = existing_meta
            .as_ref()
            .map_or("none", |m| m.installed_by.as_str());
        tracing::info!(
            expected = ?only_if_owner,
            actual = actual_owner,
            "preserving service because --only-if-owner does not match"
        );
        if !silent {
            write_stdout_line(&format!(
                "{SERVICE_NAME} preserved (installed_by={actual_owner}, requested={}).",
                only_if_owner.map_or("any", |o| o.as_str())
            ));
        }
        return Ok(());
    }

    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("opening Windows Service Control Manager")?;

    match manager.open_service(
        SERVICE_NAME,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
    ) {
        Ok(service) => {
            stop_and_wait(&service);
            service
                .delete()
                .context("deleting HareFileSearch service from SCM")?;
            tracing::info!("HareFileSearch service stopped and deleted");
            if !silent {
                write_stdout_line(&format!("{SERVICE_NAME} stopped and deleted."));
            }
        }
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) =>
        {
            tracing::info!("HareFileSearch service was not registered in SCM");
            if !silent {
                write_stdout_line(&format!("{SERVICE_NAME} is not installed."));
            }
        }
        Err(e) => return Err(e).context("opening HareFileSearch service"),
    }

    remove_portable_uninstall_entry()?;
    remove_installed_files(&install_base, &install_dir, &installed_exe, silent)?;
    remove_privileged_data_dir_under(&data_base, &data_dir)?;
    Ok(())
}

/// 清理 `<KnownProgramFiles>\Hare\FileSearch\` 中的服务二进制及空目录。
///
/// 清理前逐级校验无重解析点；删除 `hare-fs-daemon.exe` 时带瞬时锁退避重试，若进程刚停机仍未释放句柄或从自身运行，则退避改名为 `.exe.old` 并登记重启延迟删除。
fn remove_installed_files(root: &Path, dir: &Path, installed: &Path, silent: bool) -> Result<()> {
    ensure_ancestors_no_reparse_if_exists(root, installed)?;
    ensure_real_dir_if_exists(dir)?;
    let _ = std::fs::remove_file(staged_path(installed));
    let retired = retired_path(installed);
    let _ = std::fs::remove_file(&retired);

    let defer_at_reboot = |p: &Path| {
        filesearch_winfs::remove_at_reboot(p)
            .with_context(|| format!("scheduling reboot removal of {}", p.display()))
    };

    let installed_present = match std::fs::symlink_metadata(installed) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(e).with_context(|| format!("inspecting path {}", installed.display()));
        }
    };

    if installed_present {
        let current =
            std::env::current_exe().context("resolving current hare-fs-daemon.exe path")?;
        let outcome = if same_file(&current, installed) {
            retire_and_defer_with(
                installed,
                &retired,
                |p| std::fs::remove_file(p),
                |from, to| std::fs::rename(from, to),
                defer_at_reboot,
            )?
        } else {
            remove_file_with_retry_or_defer(
                installed,
                &retired,
                REMOVE_MAX_RETRIES,
                REMOVE_RETRY_DELAY,
                defer_at_reboot,
            )?
        };
        match outcome {
            RemoveOutcome::Deferred => {
                let _ = filesearch_winfs::remove_at_reboot(dir);
                if !silent {
                    write_stdout_line(&format!(
                        "{} scheduled for removal on next reboot.",
                        dir.display()
                    ));
                }
                return Ok(());
            }
            RemoveOutcome::Removed => {
                if !silent {
                    write_stdout_line(&format!("Removed {}.", installed.display()));
                }
            }
        }
    }

    if std::fs::symlink_metadata(dir).is_ok() {
        let _ = std::fs::remove_dir(dir);
    }
    if let Some(company_dir) = dir.parent()
        && std::fs::symlink_metadata(company_dir).is_ok()
    {
        let _ = std::fs::remove_dir(company_dir);
    }
    Ok(())
}

/// 安全移除 `<KnownProgramData>\Hare\FileSearch\` 及空白父公司目录。
fn remove_privileged_data_dir(data_dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(data_dir) {
        Ok(meta) => {
            if !meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                bail!(
                    "refusing to operate on non-directory or reparse point: {}",
                    data_dir.display()
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| format!("inspecting path {}", data_dir.display()));
        }
    }
    std::fs::remove_dir_all(data_dir)
        .with_context(|| format!("removing protected data directory {}", data_dir.display()))?;
    if let Some(company_dir) = data_dir.parent()
        && std::fs::symlink_metadata(company_dir).is_ok()
    {
        let _ = std::fs::remove_dir(company_dir);
    }
    Ok(())
}

/// 向标准输出打印当前 `HareFileSearch` 服务状态及元数据归属（无需管理员权限）。
pub(crate) fn status() -> Result<()> {
    let state = filesearch_winfs::service_state(SERVICE_NAME)
        .map_err(|e| anyhow::anyhow!("querying {SERVICE_NAME} state: {e}"))?;
    let meta = service_meta_path().ok().and_then(|path| {
        let base = trusted_known_base(path.parent()?).ok()?.to_path_buf();
        ensure_ancestors_no_reparse_if_exists(&base, &path).ok()?;
        read_service_meta_at(&path).ok().flatten()
    });

    match meta {
        Some(meta) => {
            write_stdout_line(&format!(
                "{SERVICE_NAME}: {state:?} (installed_by={}, version={}, protocol_version={})",
                meta.installed_by.as_str(),
                meta.version,
                meta.protocol_version
            ));
        }
        None => {
            write_stdout_line(&format!("{SERVICE_NAME}: {state:?}"));
        }
    }
    Ok(())
}

/// 请求并等待服务进入 `Stopped` 状态（有界等待约 10 秒）。
fn stop_and_wait(service: &windows_service::service::Service) {
    if let Ok(status) = service.query_status()
        && status.current_state != ServiceState::Stopped
    {
        let _ = service.stop();
        wait_for_stopped(service);
    }
}

/// 配置 SCM 崩溃自恢复策略（5 秒、30 秒、60 秒退避重启，24 小时后清零失败计数）。
fn set_failure_actions(service: &windows_service::service::Service) -> Result<()> {
    let actions = ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(5),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(30),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(60),
            },
        ]),
    };
    service.update_failure_actions(actions)?;
    service.set_failure_actions_on_non_crash_failures(true)?;
    Ok(())
}

/// 若服务尚未运行或正在启动，则请求 SCM 启动之。
fn start_if_stopped(service: &windows_service::service::Service) -> Result<()> {
    let already_up = service
        .query_status()
        .map(|s| {
            matches!(
                s.current_state,
                ServiceState::Running | ServiceState::StartPending
            )
        })
        .unwrap_or(false);
    if already_up {
        return Ok(());
    }
    match service.start::<&std::ffi::OsStr>(&[]) {
        Ok(()) => Ok(()),
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING) =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// 轮询等待服务停止，最多等待 10 秒。
fn wait_for_stopped(service: &windows_service::service::Service) {
    for _ in 0..50 {
        match service.query_status() {
            Ok(s) if s.current_state == ServiceState::Stopped => return,
            Ok(_) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => return,
        }
    }
}

/// Windows SCM 服务调度器入口；由系统以服务身份启动 `hare-fs-daemon.exe` 时调用并阻塞至服务停止。
pub(crate) fn run() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).context(
        "starting Windows service dispatcher (use 'hare-fs-daemon run --console' for foreground mode)",
    )?;
    Ok(())
}

windows_service::define_windows_service!(ffi_service_main, service_main);

/// 由 `windows_service` 宏生成的分发器在专用线程中调用的主回调函数。
fn service_main(_args: Vec<OsString>) {
    let _log_guard = init_service_tracing();
    if let Err(e) = run_service() {
        tracing::error!(error = %e, "HareFileSearch service exited with error");
    }
}

/// 运行期服务主状态机：`StartPending` 心跳 → `Running` → `StopPending` 心跳 → `Stopped`。
fn run_service() -> Result<()> {
    tracing::info!("HareFileSearch service starting");

    let (stop_tx, stop_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let handle_cell: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
    let handler_cell = handle_cell.clone();

    let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let engine_done = Arc::new(AtomicBool::new(false));
    let checkpoint = Arc::new(AtomicU32::new(0));
    let handler_stop_signal = stop_signal.clone();
    let handler_checkpoint = checkpoint.clone();
    let engine_stop_signal = stop_signal.clone();
    let engine_exit_signal = stop_signal.clone();
    let engine_exit_done = engine_done.clone();

    let event_handler = move |control: ServiceControl| -> ServiceControlHandlerResult {
        match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                signal_stopping(&handler_stop_signal);
                if let Some(handle) = handler_cell.get() {
                    let _ = handle.set_service_status(stop_pending(&handler_checkpoint));
                }
                let _ = stop_tx.send(true);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)
        .context("registering service control handler")?;
    let _ = handle_cell.set(status_handle);

    status_handle.set_service_status(status_report(
        ServiceState::StartPending,
        ServiceControlAccept::empty(),
        1,
        PENDING_WAIT_HINT,
    ))?;

    let engine_thread = std::thread::spawn(move || -> Result<()> {
        /// 后台引擎线程退出通知守卫：在 `Drop` 时置位完成标志并唤醒等待引擎退出的线程。
        ///
        /// 仅限 `run_service` 的引擎线程闭包内使用，保证正常返回、报错或 panic 都会发出退出通知。
        struct ExitNotify(
            /// 与等待方共享的 `(停止/退出状态互斥锁, 条件变量)` 句柄，避免丢失唤醒。
            Arc<(Mutex<bool>, Condvar)>,
            /// 标记引擎线程已退出的原子布尔标志（在 `Drop` 中以 `Release` 语义置为 `true`）。
            Arc<AtomicBool>,
        );
        impl Drop for ExitNotify {
            fn drop(&mut self) {
                self.1.store(true, Ordering::Release);
                let _guard = self.0.0.lock();
                self.0.1.notify_all();
            }
        }
        let _exit = ExitNotify(engine_exit_signal, engine_exit_done);
        // 显式重绑定使 `ready_tx` 声明在 `_exit` 之后，按逆序析构先断开 `ready_tx` 让 `ready_rx` 感知断连，
        // 再执行 `ExitNotify::drop` 置位 `engine_done` 并唤醒等待者。
        let ready_tx = ready_tx;
        let served = serve(stop_rx, &ready_tx, &engine_stop_signal);
        if let Err(e) = &served {
            let _ = ready_tx.send(Err(format!("{e:#}")));
        }
        served
    });

    let mut start_checkpoint = 1u32;
    let ready = loop {
        match ready_rx.recv_timeout(PENDING_HEARTBEAT) {
            Ok(result) => break result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                start_checkpoint += 1;
                status_handle.set_service_status(status_report(
                    ServiceState::StartPending,
                    ServiceControlAccept::empty(),
                    start_checkpoint,
                    PENDING_WAIT_HINT,
                ))?;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err("engine thread exited before signaling ready".to_string());
            }
        }
    };

    match ready {
        Ok(()) => {
            tracing::info!("service running; serving queries while volumes index");
            status_handle.set_service_status(status_report(
                ServiceState::Running,
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                0,
                Duration::default(),
            ))?;
        }
        Err(msg) => {
            tracing::error!(reason = %msg, "HareFileSearch service failed to start");
            status_handle
                .set_service_status(stopped_report(ServiceExitCode::ServiceSpecific(1)))?;
            let _ = engine_thread.join();
            return Err(anyhow::anyhow!(msg));
        }
    }

    wait_for_engine(
        &ready_rx,
        &stop_signal,
        &engine_done,
        PENDING_HEARTBEAT,
        || {
            let _ = status_handle.set_service_status(stop_pending(&checkpoint));
        },
    );
    let exit_code = service_exit_code(engine_thread.join());
    tracing::info!(?exit_code, "HareFileSearch service stopped");
    status_handle.set_service_status(stopped_report(exit_code))?;
    Ok(())
}

/// 启动多卷引擎与加固命名管道服务端；停机时关闭追平线程并在 3 秒硬预算内刷写脏快照。
fn serve(
    stop: watch::Receiver<bool>,
    ready: &mpsc::Sender<Result<(), String>>,
    stop_signal: &(Mutex<bool>, Condvar),
) -> Result<()> {
    let engine = supervisor::start_engine()?;
    let volumes = engine.volumes.clone();
    let ready = ready.clone();
    let served = PipeServer::run(volumes, stop, false, move || {
        let _ = ready.send(Ok(()));
    });
    signal_stopping(stop_signal);
    engine.shutdown();
    served
}

/// 将停机状态置为 `true` 并唤醒等待中的服务主线程进入 `StopPending` 心跳循环。
///
/// 参数：`stop_signal` 为 `(stopping, condvar)` 共享通知原语。
fn signal_stopping(stop_signal: &(Mutex<bool>, Condvar)) {
    let (lock, cv) = stop_signal;
    *lock.lock() = true;
    cv.notify_all();
}

/// 阻塞等待引擎线程结束；运行期零轮询休眠在条件变量上，进入停机态后才启动心跳周期上报 `StopPending`。
///
/// 参数：
/// - `ended`：引擎线程退出时断开的通道接收端；
/// - `stop_signal`：`(stopping, condvar)`，收到停机信号或引擎退出时被唤醒；
/// - `engine_done`：引擎线程结束标志（在线程正常返回或 panic 展开时置位）；
/// - `heartbeat`：停机阶段上报 `StopPending` 的心跳周期；
/// - `report`：每次停机心跳回调。
fn wait_for_engine<T>(
    ended: &mpsc::Receiver<T>,
    stop_signal: &(Mutex<bool>, Condvar),
    engine_done: &AtomicBool,
    heartbeat: Duration,
    mut report: impl FnMut(),
) {
    {
        let (lock, cv) = stop_signal;
        let mut stopping = lock.lock();
        while !*stopping && !engine_done.load(Ordering::Acquire) {
            cv.wait(&mut stopping);
        }
    }
    loop {
        match ended.recv_timeout(heartbeat) {
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {
                if *stop_signal.0.lock() {
                    report();
                }
            }
        }
    }
}

/// 构造递增检查点的 `StopPending` 状态报告。
fn stop_pending(checkpoint: &AtomicU32) -> ServiceStatus {
    status_report(
        ServiceState::StopPending,
        ServiceControlAccept::empty(),
        checkpoint.fetch_add(1, Ordering::Relaxed) + 1,
        PENDING_WAIT_HINT,
    )
}

/// 将引擎线程的结束状态映射为 SCM 退出码（仅正常受控停机返回 `NO_ERROR`）。
fn service_exit_code(engine: std::thread::Result<Result<()>>) -> ServiceExitCode {
    match engine {
        Ok(Ok(())) => ServiceExitCode::NO_ERROR,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "pipe server failed");
            ServiceExitCode::ServiceSpecific(1)
        }
        Err(_) => {
            tracing::error!("engine thread panicked");
            ServiceExitCode::ServiceSpecific(1)
        }
    }
}

/// 构建中间状态或运行状态 [`ServiceStatus`]。
fn status_report(
    state: ServiceState,
    controls_accepted: ServiceControlAccept,
    checkpoint: u32,
    wait_hint: Duration,
) -> ServiceStatus {
    ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state: state,
        controls_accepted,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint,
        wait_hint,
        process_id: None,
    }
}

/// 构建终止态 [`ServiceStatus`]。
fn stopped_report(exit_code: ServiceExitCode) -> ServiceStatus {
    ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code,
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    }
}

/// 服务日志单文件体积上限（10 MiB）。
const SERVICE_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// 服务日志保留的历史轮转分片数（`.log.1` / `.log.2`，含当前文件总计 ≤ 30 MiB）。
const SERVICE_LOG_MAX_ARCHIVES: usize = 2;
/// 服务日志写缓冲大小（16 KiB）。
const SERVICE_LOG_BUF_CAPACITY: usize = 16 * 1024;
/// 非阻塞日志后台队列上限（行数），避免突发积压占用过多内存。
const SERVICE_LOG_BUFFERED_LINES: usize = 4_096;

/// 为服务模式初始化带缓冲与体积轮转的非阻塞日志文件输出（`%SystemRoot%\Logs\Hare\hare-fs-daemon.log`）。
///
/// 日志不写往普通用户可预先创建联接目录的公共文件夹，防止 `LocalSystem` 写文件被重定向劫持；
/// 返回的 `WorkerGuard` 必须由 `service_main` 持有至服务退出，确保关停日志完整刷盘。
fn init_service_tracing() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let system_root = std::env::var("SystemRoot").ok()?;
    let dir = Path::new(&system_root).join("Logs").join("Hare");
    std::fs::create_dir_all(&dir).ok()?;
    let writer = RotatingFileWriter::open(
        dir.join("hare-fs-daemon.log"),
        SERVICE_LOG_MAX_BYTES,
        SERVICE_LOG_MAX_ARCHIVES,
    )
    .ok()?;
    let (non_blocking, guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .buffered_lines_limit(SERVICE_LOG_BUFFERED_LINES)
        .lossy(true)
        .thread_name("hare-fs-log")
        .finish(writer);
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(non_blocking)
        .try_init();
    Some(guard)
}

/// 生成第 `index` 号轮转归档路径（例如 `hare-fs-daemon.log` + `1` → `hare-fs-daemon.log.1`）。
fn archive_log_path(base: &Path, index: usize) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

/// 带写缓冲与按体积滚动轮转的日志文件写入器。
///
/// 仅限 [`init_service_tracing`] 及本文件单元测试使用；
/// 由 `tracing_appender::non_blocking` 后台线程独占写入，避免在业务线程执行同步文件 I/O。
struct RotatingFileWriter {
    /// 当前活动日志文件路径。
    path: PathBuf,
    /// 单个日志文件体积上限（字节，至少为 1）。
    max_bytes: u64,
    /// 历史轮转归档最大保留份数（0 表示不保留历史分片，直接原地截断）。
    max_archives: usize,
    /// 缓冲写入句柄；轮转重命名期间暂置为 `None` 以释放 Windows 文件句柄。
    writer: Option<std::io::BufWriter<std::fs::File>>,
    /// 当前活动文件已写入累计字节数。
    written_bytes: u64,
}

impl RotatingFileWriter {
    /// 以追加模式打开日志文件并初始化累计字节数。
    ///
    /// 参数：`path` - 活动日志文件路径；`max_bytes` - 单文件上限；`max_archives` - 保留历史分片数。
    /// 返回：已就绪的轮转写入器；创建或打开文件失败时返回 `io::Error`。
    fn open(path: PathBuf, max_bytes: u64, max_archives: usize) -> std::io::Result<Self> {
        let mut instance = Self {
            path,
            max_bytes: max_bytes.max(1),
            max_archives,
            writer: None,
            written_bytes: 0,
        };
        instance.open_append()?;
        Ok(instance)
    }

    /// 以追加模式打开活动日志文件并包裹 `BufWriter`。
    fn open_append(&mut self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.written_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.writer = Some(std::io::BufWriter::with_capacity(
            SERVICE_LOG_BUF_CAPACITY,
            file,
        ));
        Ok(())
    }

    /// 关闭当前句柄并滚动归档（`.log.{N-1}` → `.log.{N}`，`.log` → `.log.1`）；
    /// Windows 文件锁导致重命名失败或 `max_archives == 0` 时降级原地截断。
    fn rotate(&mut self) -> std::io::Result<()> {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
            drop(writer);
        }

        let file = if self.max_archives > 0 {
            let oldest = archive_log_path(&self.path, self.max_archives);
            let _ = std::fs::remove_file(&oldest);
            for index in (1..self.max_archives).rev() {
                let src = archive_log_path(&self.path, index);
                if src.exists() {
                    let dst = archive_log_path(&self.path, index + 1);
                    let _ = std::fs::remove_file(&dst);
                    let _ = std::fs::rename(&src, &dst);
                }
            }
            let first = archive_log_path(&self.path, 1);
            let _ = std::fs::remove_file(&first);
            match std::fs::rename(&self.path, &first) {
                Ok(()) => std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?,
                Err(_) => std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&self.path)?,
            }
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.path)?
        };

        self.written_bytes = 0;
        self.writer = Some(std::io::BufWriter::with_capacity(
            SERVICE_LOG_BUF_CAPACITY,
            file,
        ));
        Ok(())
    }
}

impl Write for RotatingFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.writer.is_none() {
            self.open_append()?;
        }
        if self.written_bytes > 0
            && self.written_bytes.saturating_add(buf.len() as u64) > self.max_bytes
        {
            self.rotate()?;
        }
        let written = match self.writer.as_mut() {
            Some(writer) => writer.write(buf)?,
            None => return Ok(0),
        };
        self.written_bytes = self.written_bytes.saturating_add(written as u64);
        if self.written_bytes >= self.max_bytes {
            self.rotate()?;
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(writer) = self.writer.as_mut() {
            writer.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PENDING_HEARTBEAT, PENDING_WAIT_HINT, RemoveOutcome, copy_binary,
        ensure_ancestors_no_reparse_if_exists, load_trusted_service_meta_for_install,
        remove_file_with_retry_or_defer, remove_file_with_retry_or_defer_with,
        remove_installed_files, remove_privileged_data_dir_under, rename_with_transient_retry_with,
        replace_staged_binary_with, retired_path, same_file, service_exit_code, signal_stopping,
        staged_path, stop_pending, wait_for_engine,
    };
    use parking_lot::{Condvar, Mutex};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    use windows_service::service::{ServiceControlAccept, ServiceExitCode, ServiceState};

    /// 在测试临时目录内创建 NTFS 目录联接（Junction），不跟随或破坏联接目标。
    fn create_test_junction(link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .stdout(Stdio::null())
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J {} failed", link.display());
    }

    /// 临时测试目录守卫，退出作用域时自动删除。
    struct Scratch(
        /// 临时目录路径。
        std::path::PathBuf,
    );

    impl Scratch {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after 1970")
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("hare-fs-svc-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir(&dir).expect("create scratch dir");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn staged_and_retired_paths_sit_next_to_installed_binary() {
        let installed = Path::new(r"C:\Program Files\Hare\FileSearch\hare-fs-daemon.exe");
        assert_eq!(
            staged_path(installed),
            Path::new(r"C:\Program Files\Hare\FileSearch\hare-fs-daemon.exe.new")
        );
        assert_eq!(
            retired_path(installed),
            Path::new(r"C:\Program Files\Hare\FileSearch\hare-fs-daemon.exe.old")
        );
    }

    #[test]
    fn same_file_sees_through_spelling() {
        let scratch = Scratch::new("same-file");
        let file = scratch.0.join("hare-fs-daemon.exe");
        std::fs::write(&file, b"x").expect("write file");
        let other_case = scratch.0.join(".").join("HARE-FS-DAEMON.EXE");
        assert!(same_file(&file, &other_case));
        assert!(!same_file(&file, &scratch.0.join("missing.exe")));
        assert!(!same_file(
            &scratch.0.join("missing.exe"),
            &scratch.0.join("missing.exe")
        ));
    }

    #[test]
    fn copy_binary_creates_folder_and_replaces_existing() {
        let scratch = Scratch::new("copy-binary");
        let from = scratch.0.join("built.exe");
        let to = scratch
            .0
            .join("Program Files")
            .join("Hare")
            .join("FileSearch")
            .join("hare-fs-daemon.exe");
        std::fs::write(&from, b"v1").expect("write v1");
        copy_binary(&from, &to).expect("copy v1");
        assert_eq!(std::fs::read(&to).expect("read v1"), b"v1");
        std::fs::write(&from, b"v2").expect("write v2");
        copy_binary(&from, &to).expect("copy v2");
        assert_eq!(std::fs::read(&to).expect("read v2"), b"v2");
        assert!(!staged_path(&to).exists());
    }

    #[test]
    fn stop_reports_progress_until_engine_ends() {
        let heartbeat = Duration::from_millis(20);
        let (tx, ended) = mpsc::channel::<()>();
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let engine_done = Arc::new(AtomicBool::new(false));
        let engine_stop = stop_signal.clone();
        let engine = std::thread::spawn(move || {
            std::thread::sleep(heartbeat * 5);
            signal_stopping(&engine_stop);
            std::thread::sleep(heartbeat * 10);
            drop(tx);
        });
        let mut reports = 0;
        wait_for_engine(&ended, &stop_signal, &engine_done, heartbeat, || {
            assert!(*stop_signal.0.lock());
            reports += 1;
        });
        engine.join().expect("engine thread");
        assert!(reports >= 3, "got only {reports} reports");
    }

    #[test]
    fn wait_for_engine_exits_without_reports_when_engine_ends_before_stop() {
        let (tx, ended) = mpsc::channel::<()>();
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let engine_done = Arc::new(AtomicBool::new(false));
        let exit_signal = stop_signal.clone();
        let exit_done = engine_done.clone();
        let engine = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            drop(tx);
            exit_done.store(true, Ordering::Release);
            let _guard = exit_signal.0.lock();
            exit_signal.1.notify_all();
        });
        let mut reports = 0;
        wait_for_engine(
            &ended,
            &stop_signal,
            &engine_done,
            Duration::from_secs(5),
            || reports += 1,
        );
        engine.join().expect("engine thread");
        assert_eq!(reports, 0);
    }

    #[test]
    fn stop_pending_checkpoints_grow_inside_wait_hint() {
        assert!(PENDING_WAIT_HINT >= PENDING_HEARTBEAT * 2);
        let checkpoint = AtomicU32::new(0);
        let first = stop_pending(&checkpoint);
        let second = stop_pending(&checkpoint);
        assert_eq!(first.current_state, ServiceState::StopPending);
        assert_eq!(first.controls_accepted, ServiceControlAccept::empty());
        assert_eq!(first.wait_hint, PENDING_WAIT_HINT);
        assert!(first.checkpoint > 0);
        assert!(second.checkpoint > first.checkpoint);
    }

    #[test]
    fn only_requested_stop_exits_zero() {
        assert_eq!(service_exit_code(Ok(Ok(()))), ServiceExitCode::NO_ERROR);
        let failed = service_exit_code(Ok(Err(anyhow::anyhow!("pipe connect"))));
        assert_ne!(failed, ServiceExitCode::NO_ERROR);
        let panicked = std::thread::spawn(|| -> anyhow::Result<()> { panic!("engine") }).join();
        assert_ne!(service_exit_code(panicked), ServiceExitCode::NO_ERROR);
    }

    #[test]
    fn uninstall_rejects_ancestor_junction_without_touching_target() {
        let scratch = Scratch::new("uninstall-junction");
        let fake_root = scratch.0.join("ProgramData");
        std::fs::create_dir(&fake_root).expect("create fake ProgramData");

        let target = scratch.0.join("victim");
        let target_leaf = target.join("FileSearch");
        std::fs::create_dir_all(&target_leaf).expect("create victim target");
        let sentinel = target_leaf.join("keep.txt");
        std::fs::write(&sentinel, b"must-survive").expect("write sentinel");

        let ancestor_junction = fake_root.join("Hare");
        create_test_junction(&ancestor_junction, &target);

        let evil_data_dir = ancestor_junction.join("FileSearch");
        let evil_meta_path = evil_data_dir.join("service.json");

        assert!(ensure_ancestors_no_reparse_if_exists(&fake_root, &evil_meta_path).is_err());
        assert!(remove_privileged_data_dir_under(&fake_root, &evil_data_dir).is_err());
        assert!(
            remove_installed_files(
                &fake_root,
                &evil_data_dir,
                &evil_data_dir.join("hare-fs-daemon.exe"),
                true
            )
            .is_err()
        );
        assert!(sentinel.exists(), "junction target must never be deleted");

        // `..` 路径逃逸也必须被拒绝
        let escape = fake_root.join("Hare").join("..").join("victim");
        assert!(ensure_ancestors_no_reparse_if_exists(&fake_root, &escape).is_err());

        // 正常真实目录树应通过校验并安全删除数据目录与安装目录
        let clean_root = scratch.0.join("CleanProgramData");
        let clean_data_dir = clean_root.join("Hare").join("FileSearch");
        std::fs::create_dir_all(&clean_data_dir).expect("create clean data dir");
        std::fs::write(clean_data_dir.join("service.json"), b"{}").expect("write meta");
        assert!(
            ensure_ancestors_no_reparse_if_exists(
                &clean_root,
                &clean_data_dir.join("service.json")
            )
            .is_ok()
        );
        remove_privileged_data_dir_under(&clean_root, &clean_data_dir)
            .expect("clean directory removes safely");
        assert!(!clean_root.join("Hare").exists());

        let clean_pf_root = scratch.0.join("CleanProgramFiles");
        let clean_pf_dir = clean_pf_root.join("Hare").join("FileSearch");
        std::fs::create_dir_all(&clean_pf_dir).expect("create clean pf dir");
        let clean_exe = clean_pf_dir.join("hare-fs-daemon.exe");
        std::fs::write(&clean_exe, b"bin").expect("write clean exe");
        remove_installed_files(&clean_pf_root, &clean_pf_dir, &clean_exe, true)
            .expect("clean installed files remove safely");
        assert!(!clean_pf_root.join("Hare").exists());
    }

    #[test]
    fn remove_file_with_retry_succeeds_after_transient_lock() {
        let scratch = Scratch::new("retry-transient-lock");
        let exe = scratch.0.join("hare-fs-daemon.exe");
        let retired = retired_path(&exe);
        std::fs::write(&exe, b"binary-bytes").expect("write mock exe");

        // 1. 真实 Win32 FILE_SHARE_READ 共享冲突锁（释放后重试成功删除）
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ only (no FILE_SHARE_DELETE)
            .open(&exe)
            .expect("open lock handle");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(locked);
        });

        let mut deferred = false;
        let outcome =
            remove_file_with_retry_or_defer(&exe, &retired, 30, Duration::from_millis(25), |_| {
                deferred = true;
                Ok(())
            })
            .expect("transient lock should succeed after handle closes");
        releaser.join().expect("join releaser");
        assert_eq!(outcome, RemoveOutcome::Removed);
        assert!(!deferred);
        assert!(!exe.exists());

        // 2. 确定性计数器验证前 3 次 PermissionDenied 后第 4 次成功
        let exe2 = scratch.0.join("hare-fs-daemon-2.exe");
        std::fs::write(&exe2, b"v2").expect("write exe2");
        let mut attempts = 0usize;
        let mut deferred2 = false;
        let outcome2 = remove_file_with_retry_or_defer_with(
            &exe2,
            &retired_path(&exe2),
            5,
            Duration::from_millis(1),
            |p| {
                attempts += 1;
                if attempts <= 3 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "transient lock",
                    ))
                } else {
                    std::fs::remove_file(p)
                }
            },
            |from, to| std::fs::rename(from, to),
            |_| {
                deferred2 = true;
                Ok(())
            },
        )
        .expect("should succeed on 4th attempt");
        assert_eq!(attempts, 4);
        assert_eq!(outcome2, RemoveOutcome::Removed);
        assert!(!deferred2);
    }

    #[test]
    fn remove_file_with_retry_falls_back_to_rename_and_defer_on_persistent_lock() {
        let scratch = Scratch::new("retry-persistent-lock");
        let exe = scratch.0.join("hare-fs-daemon.exe");
        let retired = retired_path(&exe);
        std::fs::write(&exe, b"locked-binary").expect("write locked exe");

        let mut attempts = 0usize;
        let mut deferred_paths = Vec::new();
        let outcome = remove_file_with_retry_or_defer_with(
            &exe,
            &retired,
            3,
            Duration::from_millis(1),
            |p| {
                // `.exe.old` 的预清理允许 NotFound，仅对目标主文件模拟持续锁死
                if p == exe {
                    attempts += 1;
                    Err(std::io::Error::from_raw_os_error(5))
                } else {
                    std::fs::remove_file(p)
                }
            },
            |from, to| std::fs::rename(from, to),
            |p| {
                deferred_paths.push(p.to_path_buf());
                Ok(())
            },
        )
        .expect("persistent lock should fall back to rename + defer");

        assert_eq!(attempts, 4);
        assert_eq!(outcome, RemoveOutcome::Deferred);
        assert!(!exe.exists());
        assert!(retired.exists());
        assert_eq!(deferred_paths, vec![retired]);
    }

    #[test]
    fn rotating_file_writer_caps_archives_and_falls_back_on_lock() {
        use super::{RotatingFileWriter, archive_log_path};
        use std::io::Write;

        let scratch = Scratch::new("rotating-log");
        let log_path = scratch.0.join("hare-fs-daemon.log");

        // 1. 超过上限时滚动归档，仅保留最多 2 份历史分片（.1 / .2），最旧分片自动淘汰。
        let mut writer = RotatingFileWriter::open(log_path.clone(), 16, 2).expect("open log");
        writer.write_all(b"chunk-01-123456\n").unwrap(); // 16 bytes -> 触发第 1 次轮转至 .1
        writer.write_all(b"chunk-02-123456\n").unwrap(); // 16 bytes -> .1 移至 .2，本块移至 .1
        writer.write_all(b"chunk-03-123456\n").unwrap(); // 16 bytes -> 淘汰旧 .2，保留 chunk-02(.2) 与 chunk-03(.1)
        writer.write_all(b"live-tail\n").unwrap();
        writer.flush().unwrap();

        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "live-tail\n");
        assert_eq!(
            std::fs::read_to_string(archive_log_path(&log_path, 1)).unwrap(),
            "chunk-03-123456\n"
        );
        assert_eq!(
            std::fs::read_to_string(archive_log_path(&log_path, 2)).unwrap(),
            "chunk-02-123456\n"
        );
        assert!(!archive_log_path(&log_path, 3).exists());

        // 2. Windows 锁冲突（未共享 FILE_SHARE_DELETE）导致重命名失败时降级原地截断，不丢后续写入。
        let locked_path = scratch.0.join("locked.log");
        std::fs::write(&locked_path, b"seed").unwrap();
        let _lock_holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&locked_path)
            .unwrap();
        let mut locked_writer =
            RotatingFileWriter::open(locked_path.clone(), 12, 2).expect("open locked");
        locked_writer.write_all(b"0123456789ab").unwrap(); // 触发轮转，rename 失败后原地截断
        locked_writer.write_all(b"fresh").unwrap();
        locked_writer.flush().unwrap();

        assert!(!archive_log_path(&locked_path, 1).exists());
        assert_eq!(std::fs::read_to_string(&locked_path).unwrap(), "fresh");
    }

    #[test]
    fn install_ignores_attacker_service_json_when_scm_missing_or_owner_unprivileged() {
        let scratch = Scratch::new("meta-trust");
        let data_dir = scratch.0.join("FileSearch");
        std::fs::create_dir(&data_dir).expect("create data_dir");
        let meta_path = data_dir.join("service.json");
        std::fs::write(
            &meta_path,
            r#"{"installed_by":"installer","version":"99.99.99","protocol_version":1}"#,
        )
        .expect("write spoofed service.json");

        // 1. 服务尚未在 SCM 注册：即使存在伪造高版本 service.json 也必须忽略，不得阻断安装。
        let meta_no_svc =
            load_trusted_service_meta_for_install(false, &data_dir, &meta_path, false, |_| {
                panic!("owner check not needed when service does not exist in SCM")
            })
            .expect("must succeed without SCM service");
        assert!(meta_no_svc.is_none());
        assert!(
            crate::service_meta::check_upgrade_allowed(meta_no_svc.as_ref(), "1.0.0", false)
                .is_ok()
        );

        // 2. 服务存在但 data_dir 或 service.json 属主非特权账户：忽略伪造元数据。
        let meta_untrusted_file =
            load_trusted_service_meta_for_install(true, &data_dir, &meta_path, false, |p| {
                Ok(p == data_dir)
            })
            .expect("untrusted service.json must be ignored");
        assert!(meta_untrusted_file.is_none());

        let meta_untrusted_dir =
            load_trusted_service_meta_for_install(true, &data_dir, &meta_path, false, |_| {
                Ok(false)
            })
            .expect("untrusted data_dir must be ignored");
        assert!(meta_untrusted_dir.is_none());

        // 3. 服务存在且 data_dir 与 service.json 均为特权属主：正常加载并执行降级保护。
        let meta_trusted =
            load_trusted_service_meta_for_install(true, &data_dir, &meta_path, false, |_| Ok(true))
                .expect("trusted service.json must load")
                .expect("expected Some(ServiceMeta)");
        assert_eq!(meta_trusted.version, "99.99.99");
        assert!(
            crate::service_meta::check_upgrade_allowed(Some(&meta_trusted), "1.0.0", false)
                .is_err()
        );
        assert!(
            crate::service_meta::check_upgrade_allowed(Some(&meta_trusted), "1.0.0", true).is_ok()
        );
    }

    #[test]
    fn copy_binary_retries_transient_rename_locks_and_cleans_staged_on_failure() {
        let scratch = Scratch::new("copy-binary-retry");
        let src = scratch.0.join("src.exe");
        let dst = scratch.0.join("dst.exe");
        std::fs::write(&src, b"v2").expect("write src");
        std::fs::write(&dst, b"v1").expect("write dst");

        // 1. 确定性重试验证：前 3 次返回 ERROR_SHARING_VIOLATION (32)，第 4 次成功。
        let mut attempts = 0usize;
        rename_with_transient_retry_with(&src, &dst, 5, Duration::from_millis(1), |from, to| {
            attempts += 1;
            if attempts <= 3 {
                Err(std::io::Error::from_raw_os_error(32))
            } else {
                std::fs::rename(from, to)
            }
        })
        .expect("transient sharing violation should succeed on retry");
        assert_eq!(attempts, 4);
        assert_eq!(std::fs::read(&dst).expect("read dst"), b"v2");

        // 2. 非瞬时错误（如 NotFound）不等待、不重试，立即失败。
        let mut non_transient_attempts = 0usize;
        let err =
            rename_with_transient_retry_with(&src, &dst, 5, Duration::from_millis(1), |_, _| {
                non_transient_attempts += 1;
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
            })
            .expect_err("non-transient error must fail immediately");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(non_transient_attempts, 1);

        // 3. 真实 Win32 共享锁（仅 FILE_SHARE_READ，无 FILE_SHARE_DELETE）在 120ms 后释放，copy_binary 重试成功。
        let from_live = scratch.0.join("built-live.exe");
        let to_live = scratch.0.join("installed-live.exe");
        std::fs::write(&from_live, b"new-binary").expect("write from_live");
        std::fs::write(&to_live, b"old-binary").expect("write to_live");
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&to_live)
            .expect("open lock handle");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(locked);
        });
        copy_binary(&from_live, &to_live).expect("copy_binary must succeed after transient lock");
        releaser.join().expect("join releaser");
        assert_eq!(
            std::fs::read(&to_live).expect("read to_live"),
            b"new-binary"
        );
        assert!(!staged_path(&to_live).exists());
    }

    #[test]
    fn replace_staged_binary_retires_persistently_locked_old_binary_and_defers_cleanup() {
        let scratch = Scratch::new("replace-retire-fallback");
        let dst = scratch.0.join("hare-fs-daemon.exe");
        let staged = staged_path(&dst);
        let retired = retired_path(&dst);
        std::fs::write(&dst, b"old-v1").expect("write old binary");
        std::fs::write(&staged, b"new-v2").expect("write staged binary");

        // 直接覆盖 dst 时持续模拟 ERROR_ACCESS_DENIED (5)，但允许先将 dst 退避改名为 .exe.old 再迁入 staged。
        let mut direct_attempts = 0usize;
        let mut deferred_paths = Vec::new();
        replace_staged_binary_with(
            &dst,
            3,
            Duration::from_millis(1),
            |p| std::fs::remove_file(p),
            |src, target| {
                if src == staged && target == dst && dst.exists() {
                    direct_attempts += 1;
                    Err(std::io::Error::from_raw_os_error(5))
                } else {
                    std::fs::rename(src, target)
                }
            },
            |p| {
                deferred_paths.push(p.to_path_buf());
                Ok(())
            },
        )
        .expect("retire fallback should move old binary aside and install staged binary");

        assert_eq!(direct_attempts, 4);
        assert_eq!(std::fs::read(&dst).expect("read new dst"), b"new-v2");
        assert_eq!(
            std::fs::read(&retired).expect("read retired old binary"),
            b"old-v1"
        );
        assert!(!staged.exists());
        assert_eq!(deferred_paths, vec![retired]);
    }

    #[test]
    fn replace_staged_binary_restores_retired_binary_when_staged_move_fails() {
        let scratch = Scratch::new("replace-retire-rollback");
        let dst = scratch.0.join("hare-fs-daemon.exe");
        let staged = staged_path(&dst);
        let retired = retired_path(&dst);
        std::fs::write(&dst, b"old-v1").expect("write old binary");
        std::fs::write(&staged, b"new-v2").expect("write staged binary");

        let mut deferred = false;
        let err = replace_staged_binary_with(
            &dst,
            2,
            Duration::from_millis(1),
            |p| std::fs::remove_file(p),
            |src, target| {
                if src == staged && target == dst {
                    Err(std::io::Error::from_raw_os_error(32))
                } else {
                    std::fs::rename(src, target)
                }
            },
            |_| {
                deferred = true;
                Ok(())
            },
        )
        .expect_err("staged move failure after retire must fail and roll back");

        assert!(err.to_string().contains("after retiring previous binary"));
        assert!(!deferred, "回滚后不得对未留存的 retired 登记重启删除");
        assert_eq!(
            std::fs::read(&dst).expect("old binary must be restored"),
            b"old-v1"
        );
        assert!(!retired.exists());
    }
}
