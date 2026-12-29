// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 单卷全量引导扫描与冷启磁盘快照恢复：
//! - 优先通过 `FSCTL_QUERY_FILE_LAYOUT` 单趟读取 MFT（含全部硬链接、大小与修改时间），
//!   仅当该通道中途终止时以 `FSCTL_ENUM_USN_DATA` 补全剩余文件名；
//! - 负责 USN 日志创建、扩容决策与冷启快照加载后的游标校验及增量追平（不匹配或回卷时自动删除坏快照并退回全量重扫）。

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use filesearch_core::index::{FrnMap, NTFS_ROOT_FRN};
use filesearch_core::layout::{RECOMMENDED_LAYOUT_FLAGS, walk_layout_buffer};
use filesearch_core::snapshot::{SnapshotError, load_verified};
use filesearch_core::source::{SyncCursor, VolumeStatus};
use filesearch_core::usn::{
    JournalInfo as CoreJournalInfo, ParsedUsnRecord, Resync, SavedCursor, validate_cursor,
    walk_enum_buffer, walk_journal_buffer,
};
use filesearch_core::{VolumeIndex, VolumeKey};
use filesearch_winfs::{
    JournalInfo, JournalQuery, VolumeHandle, VolumeInfo, WinError, create_usn_journal,
    enum_usn_data, enumerate_volumes, mft_record_count, query_file_layout, query_usn_journal,
    volume_total_bytes,
};

/// USN 日志最小容量下限（64 MiB），确保常规写入速率下在全量引导期间不发生日志回卷。
const JOURNAL_MIN_SIZE: u64 = 64 * 1024 * 1024;
/// USN 日志自动扩容上限（1 GiB）。
const JOURNAL_MAX_SIZE: u64 = 1024 * 1024 * 1024;
/// USN 日志满额时从头部裁剪的增量步长（8 MiB），避免大步长阻塞内核写入。
const JOURNAL_ALLOC_DELTA: u64 = 8 * 1024 * 1024;
/// `FSCTL_QUERY_FILE_LAYOUT` / `FSCTL_ENUM_USN_DATA` 复用的 1 MiB 原始缓冲区尺寸。
const IO_BUFFER_BYTES: usize = 1024 * 1024;
/// 磁盘快照文件允许读取的最大体积上限（1 GiB）。
pub(crate) const MAX_SNAPSHOT_FILE_BYTES: u64 = 1024 * 1024 * 1024;
/// 快照恢复追平期间单次读取 USN 日志的缓冲区大小（512 KiB）。
const SNAPSHOT_READ_BUFFER_BYTES: usize = 512 * 1024;
/// 快照子目录名（位于 `<KnownProgramData>\Hare\FileSearch\snapshots`）。
const SNAPSHOTS_SUBDIR: &str = "snapshots";
/// Win32 重解析点属性掩码，用于禁止跟随恶意符号链接或目录联接。
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 全量建库阶段返回的新建卷索引及其通道统计信息。
///
/// 由 [`build_index`] 产出，交由 `tail` 安装发布到 `VolumeState`。
pub(crate) struct BuiltIndex {
    /// 已优化存储与目录汇总后的新卷索引。
    pub index: VolumeIndex,
    /// `FSCTL_QUERY_FILE_LAYOUT` 通道耗时（秒，用于建库完成诊断日志）。
    pub layout_secs: f64,
    /// `FSCTL_ENUM_USN_DATA` 回退通道耗时（秒；仅在 `FILE_LAYOUT` 中途停止时为 `Some`）。
    pub enum_secs: Option<f64>,
    /// 标记 `FILE_LAYOUT` 是否中途停止导致部分文件缺少大小与修改时间元数据。
    pub metadata_pending: bool,
}

/// 启用当前进程的卷特权并枚举本机所有存储卷。
///
/// 返回：系统枚举到的全部卷信息；枚举 API 失败时返回错误。
pub(crate) fn list_volumes() -> Result<Vec<VolumeInfo>> {
    if let Err(e) = filesearch_winfs::enable_volume_privileges() {
        tracing::warn!(error = %e, "could not enable volume privileges; continuing");
    }
    enumerate_volumes().context("enumerating volumes")
}

/// 判断指定卷是否纳入守护进程索引范围（仅索引固定本地 NTFS 卷）。
///
/// 参数：`vol` 为卷分类信息。
/// 返回：若为固定磁盘且文件系统为 NTFS 则返回 `true`。
pub(crate) fn indexable(vol: &VolumeInfo) -> bool {
    vol.is_fixed && vol.is_ntfs
}

/// 在已打开的卷句柄上从零构建全新的 [`VolumeIndex`]。
///
/// 参数：`handle` 为卷设备句柄；`mount_prefix` 为卷展示挂载前缀；`stop` 为可选协作式停止标志（关机/卸载时中止扫盘）。
/// 返回：构建成功返回 `Ok(Some(BuiltIndex))`；被 `stop` 协作中止返回 `Ok(None)`；I/O 或解析错误返回 `Err`。
pub(crate) fn build_index(
    handle: &VolumeHandle,
    mount_prefix: &str,
    stop: Option<&AtomicBool>,
) -> Result<Option<BuiltIndex>> {
    let cancelled = || stop.is_some_and(|s| s.load(Ordering::Relaxed));
    let mut index = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
    index.set_mount_prefix(mount_prefix);

    match mft_record_count(handle) {
        Ok(records) => index.reserve_for_records(records),
        Err(e) => tracing::debug!(error = %e, "MFT record count unread; sizing dynamically"),
    }
    let mut buf = vec![0u8; IO_BUFFER_BYTES];

    let layout_start = Instant::now();
    let mut restart = true;
    let mut layout_complete = true;
    loop {
        if cancelled() {
            return Ok(None);
        }
        match query_file_layout(handle, RECOMMENDED_LAYOUT_FLAGS, restart, &mut buf) {
            Ok(Some(bytes)) => {
                let files =
                    walk_layout_buffer(&buf[..bytes]).context("parsing FILE_LAYOUT buffer")?;
                for f in &files {
                    index.insert_layout(f);
                }
                restart = false;
            }
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "FILE_LAYOUT pass stopped; enumerating remaining names without sizes/dates"
                );
                layout_complete = false;
                break;
            }
        }
    }
    let layout_secs = layout_start.elapsed().as_secs_f64();

    let mut enum_secs = None;
    if !layout_complete {
        let enum_start = Instant::now();
        let mut next_frn: u64 = 0;
        loop {
            if cancelled() {
                return Ok(None);
            }
            let Some(bytes) =
                enum_usn_data(handle, next_frn, &mut buf).context("FSCTL_ENUM_USN_DATA")?
            else {
                break;
            };
            let walk = walk_enum_buffer(&buf[..bytes]).context("parsing ENUM buffer")?;
            for rec in &walk.records {
                index.insert_enum(rec);
            }
            if walk.next_start_frn == next_frn && walk.records.is_empty() {
                break;
            }
            next_frn = walk.next_start_frn;
        }
        enum_secs = Some(enum_start.elapsed().as_secs_f64());
    }

    index.optimize_storage();
    if layout_complete {
        index.set_folder_sizes(true);
    }

    Ok(Some(BuiltIndex {
        index,
        layout_secs,
        enum_secs,
        metadata_pending: !layout_complete,
    }))
}

/// 根据卷总容量计算期望的 USN 日志上限（`1/4096` 卷大小，钳位在 64 MiB ~ 1 GiB 之间）。
fn journal_target_bytes(volume_bytes: Option<u64>) -> u64 {
    volume_bytes
        .map_or(JOURNAL_MIN_SIZE, |bytes| bytes / 4096)
        .clamp(JOURNAL_MIN_SIZE, JOURNAL_MAX_SIZE)
}

/// 判断 `FSCTL_CREATE_USN_JOURNAL` 失败错误码是否代表卷永久不支持/拒绝日志（只读卷等）。
fn create_refused(code: u32) -> bool {
    const ERROR_INVALID_FUNCTION: u32 = 1;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_WRITE_PROTECT: u32 = 19;
    const ERROR_NOT_SUPPORTED: u32 = 50;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    matches!(
        code,
        ERROR_INVALID_FUNCTION
            | ERROR_ACCESS_DENIED
            | ERROR_WRITE_PROTECT
            | ERROR_NOT_SUPPORTED
            | ERROR_INVALID_PARAMETER
    )
}

/// 卷 USN 日志初始化结果三态枚举。
///
/// 由 [`ensure_journal`] 返回，供 `tail` 决定启动实时追平、退避等待还是退化为只读快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JournalSetup {
    /// USN 日志已就绪，携带可用于追平的游标边界。
    Active(JournalInfo),
    /// 卷拒绝创建 USN 日志（如只读映像），后续不再重试或重启追平线程。
    Refused,
    /// 日志当前不可用（如正在删除中或设备未就绪），后续可退避重试并触发重建。
    Unavailable,
}

impl JournalSetup {
    /// 提取可用于增量追平的活跃日志信息；无可用日志时返回 `None`。
    pub(crate) fn cursor(self) -> Option<JournalInfo> {
        match self {
            JournalSetup::Active(c) => Some(c),
            JournalSetup::Refused | JournalSetup::Unavailable => None,
        }
    }

    /// 返回当前日志初始化结果对应的对外 [`VolumeStatus`]。
    pub(crate) fn built_status(self) -> VolumeStatus {
        match self {
            JournalSetup::Active(_) | JournalSetup::Refused => VolumeStatus::InSync,
            JournalSetup::Unavailable => VolumeStatus::Rescanning,
        }
    }
}

/// 磁盘快照冷启恢复与 USN 追平校验裁决结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryOutcome {
    /// 游标校验与增量追平完成，携带最新活跃日志游标。
    CaughtUp(JournalInfo),
    /// 游标失效、序列号不匹配、日志回卷或读取异常；已清理无效快照并要求全量重扫。
    RescanRequired,
    /// 恢复过程中收到外部停机信号协作退出。
    Stopped,
}

/// 根据快照目录与 [`VolumeKey`] 拼接规范化的卷快照文件路径（`vol_<hex_key>.zlfs.zst`）。
pub(crate) fn snapshot_path_in(dir: &Path, key: VolumeKey) -> PathBuf {
    dir.join(format!("vol_{}.zlfs.zst", key.to_hex()))
}

/// 校验目标快照路径沿途及自身不存在重解析点或非普通文件目录项。
fn verify_snapshot_file_not_reparse(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                bail!(
                    "refusing snapshot path that is a directory or reparse point: {}",
                    path.display()
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspecting snapshot path {}", path.display())),
    }
}

/// Win32 错误码：文件不存在（`ERROR_FILE_NOT_FOUND`）。
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// Win32 错误码：路径不存在（`ERROR_PATH_NOT_FOUND`）。
const ERROR_PATH_NOT_FOUND: u32 = 3;

/// 判断 [`filesearch_winfs::WinfsError`] 是否表示目标文件或父目录尚不存在。
fn is_winfs_not_found(err: &filesearch_winfs::WinfsError) -> bool {
    matches!(
        err.win32_code(),
        Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
    )
}

/// 解析用于只读加载的受信任卷快照文件路径（逐级校验无重解析点，且已存在快照必须归属特权账户）。
pub(crate) fn safe_snapshot_path_for_read(key: VolumeKey) -> Result<PathBuf> {
    let data_root =
        filesearch_winfs::program_data_root().context("resolving ProgramData root for snapshot")?;
    let base = crate::service::trusted_known_base(&data_root)?;
    let snap_path = snapshot_path_in(&data_root.join(SNAPSHOTS_SUBDIR), key);
    crate::service::ensure_ancestors_no_reparse_if_exists(base, &snap_path)?;
    verify_snapshot_file_not_reparse(&snap_path)?;
    match filesearch_winfs::verify_path_owner_is_privileged(&snap_path) {
        Ok(true) => {}
        Ok(false) => {
            bail!(
                "refusing snapshot file not owned by LocalSystem or Administrators: {}",
                snap_path.display()
            );
        }
        Err(e) if is_winfs_not_found(&e) => {}
        Err(e) => {
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("verifying snapshot owner {}", snap_path.display()));
        }
    }
    Ok(snap_path)
}

/// 确保 `<KnownProgramData>\Hare\FileSearch\snapshots` 目录存在且具备受保护 ACL（仅 `SYSTEM` + `Administrators`），并校验无重解析点。
pub(crate) fn ensure_daemon_snapshot_dir() -> Result<PathBuf> {
    let data_root =
        filesearch_winfs::program_data_root().context("resolving ProgramData root for snapshot")?;
    let base = crate::service::trusted_known_base(&data_root)?;
    let snap_dir = data_root.join(SNAPSHOTS_SUBDIR);
    crate::service::ensure_ancestors_no_reparse_if_exists(base, &snap_dir)?;
    filesearch_winfs::ensure_privileged_data_dir(&snap_dir)
        .context("hardening privileged snapshot directory")?;
    Ok(snap_dir)
}

/// 尝试从 `snap_path` 加载并完整性校验卷快照，将其状态置为 [`VolumeStatus::RecoveringSnapshot`]。
///
/// 在读取或删除前强制校验文件属主为 `LocalSystem` 或 `Administrators`：
/// 非特权属主文件、重解析点或属主校验失败的文件一律直接拒绝（不读取、不删除）并返回 `None`；
/// 仅当特权属主快照本身损坏、格式不兼容或卷序列号不匹配时，才自动删除无效快照并返回 `None`。
pub(crate) fn try_load_volume_snapshot(
    snap_path: &Path,
    expected_volume_serial: u64,
    mount_prefix: &str,
) -> Option<(SyncCursor, VolumeIndex)> {
    try_load_volume_snapshot_with(
        snap_path,
        expected_volume_serial,
        mount_prefix,
        filesearch_winfs::verify_path_owner_is_privileged,
    )
}

/// 可注入属主校验谓词的卷快照加载实现（供生产委托及单元测试覆盖特权/非特权属主分支）。
///
/// 参数：
/// - `snap_path`：快照文件路径；
/// - `expected_volume_serial`：期望匹配的卷序列号；
/// - `mount_prefix`：卷挂载前缀；
/// - `verify_owner`：返回文件是否归属 `LocalSystem`/`Administrators` 的回调。
///
/// 返回：校验通过返回 `Some((cursor, index))`；缺失、非特权属主或损坏时返回 `None`。
pub(crate) fn try_load_volume_snapshot_with<F>(
    snap_path: &Path,
    expected_volume_serial: u64,
    mount_prefix: &str,
    verify_owner: F,
) -> Option<(SyncCursor, VolumeIndex)>
where
    F: FnOnce(&Path) -> std::result::Result<bool, filesearch_winfs::WinfsError>,
{
    match std::fs::symlink_metadata(snap_path) {
        Ok(meta) => {
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                tracing::warn!(
                    path = %snap_path.display(),
                    "snapshot path is a reparse point; refusing without reading or deleting"
                );
                return None;
            }
            if meta.is_dir() {
                tracing::warn!(path = %snap_path.display(), "snapshot path is unexpectedly a directory");
                return None;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(path = %snap_path.display(), error = %e, "failed to inspect snapshot metadata");
            return None;
        }
    }

    match verify_owner(snap_path) {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                volume = mount_prefix,
                path = %snap_path.display(),
                "snapshot file is not owned by LocalSystem or Administrators; refusing without reading or deleting"
            );
            return None;
        }
        Err(e) if is_winfs_not_found(&e) => return None,
        Err(e) => {
            tracing::warn!(
                volume = mount_prefix,
                path = %snap_path.display(),
                error = %e,
                "failed to verify snapshot file owner; refusing without reading or deleting"
            );
            return None;
        }
    }

    let (cursor, mut index) = match load_verified(snap_path, MAX_SNAPSHOT_FILE_BYTES) {
        Ok(loaded) => loaded,
        Err(SnapshotError::NotFound(_)) => return None,
        Err(e) => {
            tracing::warn!(
                volume = mount_prefix,
                path = %snap_path.display(),
                error = %e,
                "invalid or corrupted snapshot; deleting and falling back to full MFT bootstrap"
            );
            let _ = std::fs::remove_file(snap_path);
            return None;
        }
    };

    let SyncCursor::NtfsUsn { volume_serial, .. } = cursor else {
        tracing::warn!(
            volume = mount_prefix,
            path = %snap_path.display(),
            "snapshot cursor is not NtfsUsn; deleting and falling back to full MFT bootstrap"
        );
        let _ = std::fs::remove_file(snap_path);
        return None;
    };
    if volume_serial != expected_volume_serial {
        tracing::warn!(
            volume = mount_prefix,
            expected_serial = expected_volume_serial,
            snapshot_serial = volume_serial,
            "snapshot volume serial mismatch; deleting and falling back to full MFT bootstrap"
        );
        let _ = std::fs::remove_file(snap_path);
        return None;
    }

    index.set_mount_prefix(mount_prefix);
    index.set_status(VolumeStatus::RecoveringSnapshot);
    index.set_cursor(Some(cursor));
    Some((cursor, index))
}

/// 基于已加载的磁盘快照游标，校验实时卷日志状态并追平离线期间的全部 USN 变更。
///
/// 仅当实时卷序列号、日志 ID 与有效 USN 窗口完全一致且追平读取无断层时返回 [`RecoveryOutcome::CaughtUp`]；
/// 任何不匹配或读取/回卷错误都会删除无效快照文件并返回 [`RecoveryOutcome::RescanRequired`]。
pub(crate) fn catch_up_snapshot_with<Q, R, B>(
    snapshot_path: &Path,
    expected_volume_serial: u64,
    saved_cursor: SyncCursor,
    stop: &AtomicBool,
    mut query_journal: Q,
    mut read_journal: R,
    mut on_batch: B,
) -> RecoveryOutcome
where
    Q: FnMut() -> JournalSetup,
    R: FnMut(i64, u64, &mut [u8]) -> Result<usize, WinError>,
    B: FnMut(&[ParsedUsnRecord], i64) -> Result<(), String>,
{
    let SyncCursor::NtfsUsn {
        volume_serial,
        journal_id,
        next_usn,
    } = saved_cursor
    else {
        let _ = std::fs::remove_file(snapshot_path);
        return RecoveryOutcome::RescanRequired;
    };

    if volume_serial != expected_volume_serial {
        tracing::warn!(
            expected_serial = expected_volume_serial,
            snapshot_serial = volume_serial,
            "snapshot volume serial mismatch during USN catch-up; discarding snapshot"
        );
        let _ = std::fs::remove_file(snapshot_path);
        return RecoveryOutcome::RescanRequired;
    }

    let live = match query_journal() {
        JournalSetup::Active(info) => info,
        JournalSetup::Refused | JournalSetup::Unavailable => {
            tracing::warn!(
                "live USN journal unavailable for snapshot catch-up; discarding snapshot"
            );
            let _ = std::fs::remove_file(snapshot_path);
            return RecoveryOutcome::RescanRequired;
        }
    };

    let core_live = CoreJournalInfo {
        journal_id: live.journal_id,
        first_usn: live.first_usn,
        next_usn: live.next_usn,
        lowest_valid_usn: live.lowest_valid_usn,
        max_usn: live.max_usn,
    };
    if let Resync::FullRescan(reason) = validate_cursor(
        &SavedCursor {
            journal_id,
            next_usn,
        },
        &core_live,
    ) {
        tracing::warn!(
            ?reason,
            saved_journal = journal_id,
            live_journal = live.journal_id,
            saved_usn = next_usn,
            first_usn = live.first_usn,
            live_next_usn = live.next_usn,
            "snapshot cursor failed validation; discarding snapshot for full rescan"
        );
        let _ = std::fs::remove_file(snapshot_path);
        return RecoveryOutcome::RescanRequired;
    }

    let mut start_usn = next_usn;
    let mut buf = vec![0u8; SNAPSHOT_READ_BUFFER_BYTES];
    while start_usn < live.next_usn {
        if stop.load(Ordering::Acquire) {
            return RecoveryOutcome::Stopped;
        }
        let bytes = match read_journal(start_usn, journal_id, &mut buf) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    start_usn,
                    journal_id,
                    "USN catch-up read failed; discarding snapshot for full rescan"
                );
                let _ = std::fs::remove_file(snapshot_path);
                return RecoveryOutcome::RescanRequired;
            }
        };
        let walk = match walk_journal_buffer(&buf[..bytes]) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(
                    error = ?e,
                    start_usn,
                    journal_id,
                    "USN catch-up buffer parse failed; discarding snapshot for full rescan"
                );
                let _ = std::fs::remove_file(snapshot_path);
                return RecoveryOutcome::RescanRequired;
            }
        };
        if walk.records.is_empty() {
            if walk.next_usn <= start_usn {
                break;
            }
            start_usn = walk.next_usn;
            continue;
        }
        if let Err(detail) = on_batch(&walk.records, walk.next_usn) {
            tracing::warn!(
                detail,
                "USN catch-up batch apply failed; discarding snapshot for full rescan"
            );
            let _ = std::fs::remove_file(snapshot_path);
            return RecoveryOutcome::RescanRequired;
        }
        if walk.next_usn <= start_usn {
            break;
        }
        start_usn = walk.next_usn;
    }

    if stop.load(Ordering::Acquire) {
        return RecoveryOutcome::Stopped;
    }

    RecoveryOutcome::CaughtUp(JournalInfo {
        next_usn: start_usn,
        ..live
    })
}

/// 在线后台快照保存入口：将锁外捕获的 [`EncodedSnapshot`] 流式压缩并原子写入受保护快照目录。
///
/// 校验目标路径无重解析点，并确保 `<KnownProgramData>\Hare\FileSearch\snapshots` 具备受保护 ACL。
pub(crate) fn save_volume_snapshot_encoded(
    key: VolumeKey,
    encoded: &filesearch_core::snapshot::EncodedSnapshot,
    compression_level: i32,
    cancel: Option<&AtomicBool>,
) -> Result<bool> {
    let snap_dir = ensure_daemon_snapshot_dir()?;
    let snap_path = snapshot_path_in(&snap_dir, key);
    verify_snapshot_file_not_reparse(&snap_path)?;
    filesearch_core::snapshot::write_encoded_atomic(&snap_path, encoded, compression_level, cancel)
        .with_context(|| format!("writing snapshot {}", snap_path.display()))
}

/// 停机无并发读写快照保存入口：直接从 [`VolumeIndex`] 全链路零缓冲流式编码、压缩并原子落盘。
///
/// 仅限 `Engine::shutdown` 在管道服务与所有追平线程均已退出后调用；
/// 在线后台保存必须继续使用 [`save_volume_snapshot_encoded`]，以免拉长读锁在 `parking_lot::RwLock`
/// 写者优先策略下阻塞实时查询。
pub(crate) fn save_volume_snapshot_streaming(
    key: VolumeKey,
    cursor: &SyncCursor,
    index: &VolumeIndex,
    compression_level: i32,
    cancel: Option<&AtomicBool>,
) -> Result<bool> {
    let snap_dir = ensure_daemon_snapshot_dir()?;
    let snap_path = snapshot_path_in(&snap_dir, key);
    verify_snapshot_file_not_reparse(&snap_path)?;
    filesearch_core::snapshot::save_streaming_atomic(
        &snap_path,
        cursor,
        index,
        compression_level,
        cancel,
    )
    .with_context(|| format!("streaming snapshot {}", snap_path.display()))
}

/// 查询并在必要时创建或扩容卷上的 USN 变更日志。
///
/// 参数：`handle` 为卷句柄；`guid_path` 为卷 GUID 路径（用于查询卷总容量以计算目标日志尺寸）。
/// 返回：[`JournalSetup`]，永不因无日志而中断引导扫描。
pub(crate) fn ensure_journal(handle: &VolumeHandle, guid_path: &str) -> JournalSetup {
    let target = journal_target_bytes(volume_total_bytes(guid_path).ok());
    setup_journal(
        target,
        || query_usn_journal(handle),
        |size| create_usn_journal(handle, size, JOURNAL_ALLOC_DELTA),
    )
}

/// 执行 USN 日志查询、创建或扩容决策的纯状态机辅助函数（注入 `query`/`create` 回调以支持单元测试）。
fn setup_journal(
    target: u64,
    mut query: impl FnMut() -> Result<JournalQuery, WinError>,
    mut create: impl FnMut(u64) -> Result<(), WinError>,
) -> JournalSetup {
    match query() {
        Ok(JournalQuery::Active(info)) => {
            if info.maximum_size >= target {
                return JournalSetup::Active(info);
            }
            let wanted_mib = target / (1024 * 1024);
            let actual_mib = info.maximum_size / (1024 * 1024);
            if let Err(e) = create(target) {
                tracing::error!(
                    error = %e,
                    wanted_mib,
                    actual_mib,
                    "could not grow USN journal; continuing with current size"
                );
                return JournalSetup::Active(info);
            }
            match query() {
                Ok(JournalQuery::Active(grown)) => {
                    let to_mib = grown.maximum_size / (1024 * 1024);
                    if grown.maximum_size > info.maximum_size {
                        tracing::info!(from_mib = actual_mib, to_mib, "grew USN journal");
                    } else {
                        tracing::debug!(
                            wanted_mib,
                            actual_mib,
                            "USN journal size unchanged; filesystem capped it"
                        );
                    }
                    JournalSetup::Active(grown)
                }
                other => {
                    tracing::error!(
                        state = ?other,
                        "journal state changed right after growing; keeping earlier cursor"
                    );
                    JournalSetup::Active(info)
                }
            }
        }
        Ok(JournalQuery::NotActive) => match create(target) {
            Ok(()) => match query() {
                Ok(JournalQuery::Active(info)) => JournalSetup::Active(info),
                Ok(other) => {
                    tracing::warn!(
                        state = ?other,
                        "created USN journal but not active yet; live updates unavailable"
                    );
                    JournalSetup::Unavailable
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "created USN journal but re-query failed; live updates unavailable"
                    );
                    JournalSetup::Unavailable
                }
            },
            Err(e) if create_refused(e.code) => {
                tracing::warn!(
                    error = %e,
                    "no USN journal and volume refused creation; serving as static snapshot"
                );
                JournalSetup::Refused
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "could not create USN journal yet; live updates unavailable"
                );
                JournalSetup::Unavailable
            }
        },
        Ok(JournalQuery::DeleteInProgress) => {
            tracing::warn!("USN journal deletion in progress; live updates unavailable");
            JournalSetup::Unavailable
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not query USN journal; live updates unavailable");
            JournalSetup::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_WRITE_PROTECT: u32 = 19;
    const ERROR_NOT_READY: u32 = 21;

    fn info(maximum_size: u64) -> JournalInfo {
        JournalInfo {
            journal_id: 7,
            first_usn: 0,
            next_usn: 4096,
            lowest_valid_usn: 0,
            max_usn: i64::MAX,
            maximum_size,
        }
    }

    fn err(code: u32) -> WinError {
        WinError {
            code,
            context: "test",
        }
    }

    fn setup(
        queries: Vec<Result<JournalQuery, WinError>>,
        create: Result<(), WinError>,
    ) -> (JournalSetup, usize) {
        let mut answers = queries.into_iter();
        let mut creates = 0;
        let got = setup_journal(
            64 * MIB,
            || answers.next().expect("one journal query too many"),
            |_| {
                creates += 1;
                create.clone()
            },
        );
        (got, creates)
    }

    #[test]
    fn journal_target_scales_with_the_volume_between_the_clamps() {
        assert_eq!(journal_target_bytes(None), JOURNAL_MIN_SIZE);
        assert_eq!(journal_target_bytes(Some(0)), JOURNAL_MIN_SIZE);
        assert_eq!(journal_target_bytes(Some(256 * GIB)), 64 * MIB);
        assert_eq!(journal_target_bytes(Some(2048 * GIB)), 512 * MIB);
        assert_eq!(journal_target_bytes(Some(4096 * GIB)), GIB);
        assert_eq!(journal_target_bytes(Some(16 * 1024 * GIB)), GIB);
    }

    #[test]
    fn only_a_refused_create_means_the_volume_never_gets_a_journal() {
        use JournalQuery::{DeleteInProgress, NotActive};
        assert_eq!(
            setup(vec![Err(err(ERROR_NOT_READY))], Ok(())),
            (JournalSetup::Unavailable, 0)
        );
        assert_eq!(
            setup(vec![Ok(DeleteInProgress)], Ok(())),
            (JournalSetup::Unavailable, 0)
        );
        assert_eq!(
            setup(vec![Ok(NotActive), Ok(NotActive)], Ok(())),
            (JournalSetup::Unavailable, 1)
        );
        assert_eq!(
            setup(vec![Ok(NotActive), Err(err(ERROR_NOT_READY))], Ok(())),
            (JournalSetup::Unavailable, 1)
        );
        assert_eq!(
            setup(vec![Ok(NotActive)], Err(err(ERROR_WRITE_PROTECT))),
            (JournalSetup::Refused, 1)
        );
    }

    #[test]
    fn a_create_that_fails_for_now_is_unavailable_not_refused() {
        use JournalQuery::NotActive;
        for code in [
            ERROR_NOT_READY,
            112,
            121,
            170,
            995,
            1117,
            1450,
            filesearch_winfs::ERROR_JOURNAL_DELETE_IN_PROGRESS,
        ] {
            assert_eq!(
                setup(vec![Ok(NotActive)], Err(err(code))),
                (JournalSetup::Unavailable, 1),
                "create error {code}"
            );
        }
        for code in [1, ERROR_ACCESS_DENIED, ERROR_WRITE_PROTECT, 50, 87] {
            assert_eq!(
                setup(vec![Ok(NotActive)], Err(err(code))),
                (JournalSetup::Refused, 1),
                "create error {code}"
            );
        }
    }

    #[test]
    fn journal_setup_maps_to_expected_volume_status() {
        assert_eq!(
            JournalSetup::Active(info(GIB)).built_status(),
            VolumeStatus::InSync
        );
        assert_eq!(JournalSetup::Refused.built_status(), VolumeStatus::InSync);
        assert_eq!(
            JournalSetup::Unavailable.built_status(),
            VolumeStatus::Rescanning
        );
    }

    #[test]
    fn an_active_journal_is_used_grown_or_not() {
        use JournalQuery::{Active, NotActive};
        assert_eq!(
            setup(vec![Ok(Active(info(GIB)))], Ok(())),
            (JournalSetup::Active(info(GIB)), 0)
        );
        assert_eq!(
            setup(vec![Ok(Active(info(MIB)))], Err(err(ERROR_ACCESS_DENIED))),
            (JournalSetup::Active(info(MIB)), 1)
        );
        assert_eq!(
            setup(
                vec![Ok(Active(info(MIB))), Ok(Active(info(64 * MIB)))],
                Ok(())
            ),
            (JournalSetup::Active(info(64 * MIB)), 1)
        );
        assert_eq!(
            setup(vec![Ok(NotActive), Ok(Active(info(64 * MIB)))], Ok(())),
            (JournalSetup::Active(info(64 * MIB)), 1)
        );
    }

    #[test]
    fn usn_catchup_mismatch_discards_snapshot_and_requests_rescan() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_nanos();
        let scratch =
            std::env::temp_dir().join(format!("hare-fs-boot-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&scratch).expect("create scratch");

        let serial = 0x1122_3344_5566_7788u64;
        let saved_cursor = SyncCursor::NtfsUsn {
            volume_serial: serial,
            journal_id: 100,
            next_usn: 5000,
        };
        let stop = AtomicBool::new(false);

        // 场景 1：实时卷 journal_id=101 与快照 journal_id=100 不匹配 -> 删除快照并请求重扫。
        let snap1 = scratch.join("vol_mismatch.zlfs.zst");
        std::fs::write(&snap1, b"dummy-snapshot-1").expect("write snap1");
        let decision1 = catch_up_snapshot_with(
            &snap1,
            serial,
            saved_cursor,
            &stop,
            || {
                JournalSetup::Active(JournalInfo {
                    journal_id: 101,
                    first_usn: 0,
                    next_usn: 6000,
                    lowest_valid_usn: 0,
                    max_usn: i64::MAX,
                    maximum_size: 64 * MIB,
                })
            },
            |_, _, _| panic!("read_journal must not be called on journal_id mismatch"),
            |_, _| Ok(()),
        );
        assert_eq!(decision1, RecoveryOutcome::RescanRequired);
        assert!(!snap1.exists(), "invalid snapshot must be deleted");

        // 场景 2：journal_id 一致但读取追平时返回 ERROR_JOURNAL_ENTRY_DELETED -> 删除快照并请求重扫。
        let snap2 = scratch.join("vol_wrapped.zlfs.zst");
        std::fs::write(&snap2, b"dummy-snapshot-2").expect("write snap2");
        let decision2 = catch_up_snapshot_with(
            &snap2,
            serial,
            saved_cursor,
            &stop,
            || {
                JournalSetup::Active(JournalInfo {
                    journal_id: 100,
                    first_usn: 4000,
                    next_usn: 6000,
                    lowest_valid_usn: 0,
                    max_usn: i64::MAX,
                    maximum_size: 64 * MIB,
                })
            },
            |_, _, _| Err(err(filesearch_winfs::ERROR_JOURNAL_ENTRY_DELETED)),
            |_, _| Ok(()),
        );
        assert_eq!(decision2, RecoveryOutcome::RescanRequired);
        assert!(!snap2.exists(), "wrapped snapshot must be deleted");

        // 场景 3：卷序列号不匹配 -> 删除快照并请求重扫。
        let snap3 = scratch.join("vol_wrong_serial.zlfs.zst");
        std::fs::write(&snap3, b"dummy-snapshot-3").expect("write snap3");
        let decision3 = catch_up_snapshot_with(
            &snap3,
            serial ^ 1,
            saved_cursor,
            &stop,
            || panic!("query_journal must not run on serial mismatch"),
            |_, _, _| unreachable!(),
            |_, _| Ok(()),
        );
        assert_eq!(decision3, RecoveryOutcome::RescanRequired);
        assert!(!snap3.exists(), "wrong-serial snapshot must be deleted");

        // 场景 4：first_usn > saved.next_usn（日志前部已裁剪覆盖）-> 删除快照并请求重扫。
        let snap4 = scratch.join("vol_purged.zlfs.zst");
        std::fs::write(&snap4, b"dummy-snapshot-4").expect("write snap4");
        let decision4 = catch_up_snapshot_with(
            &snap4,
            serial,
            saved_cursor,
            &stop,
            || {
                JournalSetup::Active(JournalInfo {
                    journal_id: 100,
                    first_usn: 5001,
                    next_usn: 6000,
                    lowest_valid_usn: 0,
                    max_usn: i64::MAX,
                    maximum_size: 64 * MIB,
                })
            },
            |_, _, _| unreachable!(),
            |_, _| Ok(()),
        );
        assert_eq!(decision4, RecoveryOutcome::RescanRequired);
        assert!(!snap4.exists(), "purged snapshot must be deleted");

        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn build_usn_v2_buffer(
        next_usn: i64,
        frn: u64,
        parent_frn: u64,
        usn: i64,
        reason: u32,
        name: &str,
    ) -> Vec<u8> {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let name_len = (wide.len() * 2) as u16;
        let name_off = 60u16;
        let raw_len = 60usize + wide.len() * 2;
        let record_len = ((raw_len + 7) & !7) as u32;
        let mut buf = vec![0u8; 8 + record_len as usize];
        buf[0..8].copy_from_slice(&next_usn.to_le_bytes());
        let rec = &mut buf[8..];
        rec[0..4].copy_from_slice(&record_len.to_le_bytes());
        rec[4..6].copy_from_slice(&2u16.to_le_bytes()); // major v2
        rec[6..8].copy_from_slice(&0u16.to_le_bytes());
        rec[8..16].copy_from_slice(&frn.to_le_bytes());
        rec[16..24].copy_from_slice(&parent_frn.to_le_bytes());
        rec[24..32].copy_from_slice(&usn.to_le_bytes());
        rec[32..40].copy_from_slice(&133_600_000_000_000_000i64.to_le_bytes());
        rec[40..44].copy_from_slice(&reason.to_le_bytes());
        rec[52..56].copy_from_slice(&0x20u32.to_le_bytes()); // archive file
        rec[56..58].copy_from_slice(&name_len.to_le_bytes());
        rec[58..60].copy_from_slice(&name_off.to_le_bytes());
        for (i, &u) in wide.iter().enumerate() {
            rec[60 + i * 2..62 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        buf
    }

    #[test]
    fn usn_catchup_replays_offline_records_and_keeps_snapshot() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_nanos();
        let scratch = std::env::temp_dir().join(format!(
            "hare-fs-boot-catchup-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&scratch).expect("create scratch");

        let serial = 0xAA55_1234_5678_9ABCu64;
        let snap_path = scratch.join("vol_valid.zlfs.zst");
        let mut idx = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        idx.set_mount_prefix(r"C:\");
        let saved_cursor = SyncCursor::NtfsUsn {
            volume_serial: serial,
            journal_id: 100,
            next_usn: 5000,
        };
        filesearch_core::snapshot::save_atomic(&snap_path, &saved_cursor, &idx)
            .expect("save valid snapshot");

        // 1. 非特权属主快照（Ok(false)）必须被拒绝且不被删除。
        assert!(
            try_load_volume_snapshot_with(&snap_path, serial, r"C:\", |_| Ok(false)).is_none(),
            "unprivileged snapshot owner must be rejected"
        );
        assert!(
            snap_path.exists(),
            "unprivileged snapshot must not be deleted"
        );

        // 在非提权测试进程中，真实 Win32 属主校验也必须拒绝当前用户创建的文件且不删除。
        if !filesearch_winfs::is_elevated() {
            assert!(try_load_volume_snapshot(&snap_path, serial, r"C:\").is_none());
            assert!(snap_path.exists());
        }

        // 2. 特权属主校验通过后，合法快照加载为 RecoveringSnapshot 并进入 USN 追平。
        let (loaded_cursor, loaded_index) =
            try_load_volume_snapshot_with(&snap_path, serial, r"C:\", |_| Ok(true))
                .expect("load valid privileged snapshot");
        assert_eq!(loaded_index.status(), &VolumeStatus::RecoveringSnapshot);
        assert!(loaded_index.is_incomplete());
        assert_eq!(loaded_cursor, saved_cursor);

        let raw_buf = build_usn_v2_buffer(
            5200,
            42,
            NTFS_ROOT_FRN.0,
            5080,
            filesearch_core::usn::record::USN_REASON_FILE_CREATE,
            "offline_added.txt",
        );
        let stop = AtomicBool::new(false);
        let mut applied_names = Vec::new();
        let outcome = catch_up_snapshot_with(
            &snap_path,
            serial,
            loaded_cursor,
            &stop,
            || {
                JournalSetup::Active(JournalInfo {
                    journal_id: 100,
                    first_usn: 4000,
                    next_usn: 5200,
                    lowest_valid_usn: 0,
                    max_usn: i64::MAX,
                    maximum_size: 64 * MIB,
                })
            },
            |start_usn, jid, out| {
                assert_eq!(start_usn, 5000);
                assert_eq!(jid, 100);
                out[..raw_buf.len()].copy_from_slice(&raw_buf);
                Ok(raw_buf.len())
            },
            |records, next_usn| {
                assert_eq!(next_usn, 5200);
                for r in records {
                    applied_names.push(String::from_utf8_lossy(&r.name).into_owned());
                }
                Ok(())
            },
        );
        assert_eq!(
            outcome,
            RecoveryOutcome::CaughtUp(JournalInfo {
                journal_id: 100,
                first_usn: 4000,
                next_usn: 5200,
                lowest_valid_usn: 0,
                max_usn: i64::MAX,
                maximum_size: 64 * MIB,
            })
        );
        assert_eq!(applied_names, vec!["offline_added.txt"]);
        assert!(snap_path.exists(), "valid snapshot must be preserved");

        // 损坏快照在确认特权属主后应自动删除坏文件并返回 None
        std::fs::write(&snap_path, b"corrupt-bytes").expect("write corrupt");
        assert!(try_load_volume_snapshot_with(&snap_path, serial, r"C:\", |_| Ok(false)).is_none());
        assert!(
            snap_path.exists(),
            "corrupt file with untrusted owner must not be deleted"
        );
        assert!(try_load_volume_snapshot_with(&snap_path, serial, r"C:\", |_| Ok(true)).is_none());
        assert!(
            !snap_path.exists(),
            "corrupt privileged snapshot must be removed"
        );

        // 重解析点（目录联接）路径必须被拒绝而不被跟随
        let target_dir = scratch.join("real_target");
        std::fs::create_dir_all(&target_dir).expect("create target");
        let junction_path = scratch.join("vol_junction.zlfs.zst");
        let mklink = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junction_path)
            .arg(&target_dir)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("spawn mklink /J");
        assert!(mklink.success(), "mklink /J failed");
        assert!(verify_snapshot_file_not_reparse(&junction_path).is_err());

        let _ = std::fs::remove_dir_all(&scratch);
    }
}
