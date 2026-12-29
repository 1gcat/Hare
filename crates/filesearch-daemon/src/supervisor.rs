// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 多卷监管器与守护进程引擎装配：
//! 负责固定 NTFS 卷发现/热插拔响应、冷启磁盘快照校验加载、追平线程心跳巡检、
//! 同步 I/O 卡死取消（`CancelSynchronousIo`）、有界重启预算、工作集内存修剪/常驻控制、
//! 后台脏阈值快照持久化以及停机时严格 3 秒硬预算内的快速刷盘。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use filesearch_core::VolumeKey;
use filesearch_core::snapshot::{
    DEFAULT_COMPRESSION_LEVEL, EncodedSnapshot, FAST_COMPRESSION_LEVEL, encode_snapshot,
};
use filesearch_core::source::{SyncCursor, VolumeStatus};
use filesearch_winfs::{DeviceEvent, DeviceNotification, VolumeInfo, WinError};
use parking_lot::{Condvar, Mutex};

use crate::alloc;
use crate::bootstrap;
use crate::tail::{self, Pulse, TailHandle, awake_secs};
use crate::volume_state::{VolumeRegistry, VolumeState, volume_key_from_guid, volume_serial_of};

/// 监管器巡检周期（决定新插入固定盘被发现的最大延迟）。
const SCAN_INTERVAL: Duration = Duration::from_secs(30);
/// 等待卷列表枚举线程的最大超时（防止病态设备阻塞其它卷的健康巡检）。
const LISTING_WAIT: Duration = Duration::from_secs(2);
/// 心跳停滞超时：超过该时长无新 Beat 则认定卡死在内核 IRP，发起 `CancelSynchronousIo`。
const BEAT_STALL: Duration = Duration::from_secs(300);
/// 全量重建忙碌态超时阈值（30 分钟）。
const BUSY_STALL: Duration = Duration::from_secs(30 * 60);
/// 连续重启预算上限；连续健康运行 [`HEALTHY_AFTER`] 后退还预算。
const MAX_REVIVES: u32 = 3;
/// 重启线程连续健康打点的达标时长（10 分钟唤醒时间）。
const HEALTHY_AFTER: Duration = Duration::from_secs(10 * 60);
/// 可计入健康锚点的心跳新鲜度上限（60 秒）。
const BEAT_FRESH: Duration = Duration::from_secs(60);
/// 收到设备安全弹出问询后，等待监管器释放卷句柄的最长超时。
const RELEASE_WAIT: Duration = Duration::from_secs(12);
/// 未收到 Windows 弹出结果通知时的移除锁定有效期。
const REMOVAL_OUTCOME_WAIT: Duration = Duration::from_secs(60);
/// 优雅退出轮询间隔（250 ms）。
const TEARDOWN_POLL: Duration = Duration::from_millis(250);
/// 所有追平线程共享的总停机宽限（5 s）。
const TEARDOWN_WAIT: Duration = Duration::from_secs(5);
/// 所有在途启动工作线程共享的总收尾宽限（3 s）。
const PENDING_DRAIN_WAIT: Duration = Duration::from_secs(3);
/// 后台快照持久化工作线程最大唤醒巡检间隔（15 s）。
const SNAPSHOT_WORKER_POLL: Duration = Duration::from_secs(15);
/// 后台快照落盘失败后的单卷退避冷却时长（5 分钟），避免持续日志或磁盘写失败风暴。
const SNAPSHOT_ERROR_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// `SERVICE_CONTROL_STOP` / `SHUTDOWN` 停机阶段脏快照刷盘严格总超时预算（3 s）。
const SHUTDOWN_SNAPSHOT_BUDGET: Duration = Duration::from_secs(3);
const RELEASE_MAX: Duration = PENDING_DRAIN_WAIT
    .saturating_add(TEARDOWN_WAIT)
    .saturating_add(TEARDOWN_POLL);
const SUPERVISOR_JOIN_WAIT: Duration = RELEASE_MAX
    .saturating_mul(2)
    .saturating_add(Duration::from_millis(3_500));

/// 守护进程运行期引擎句柄（控制台模式与 Windows Service 模式共用）。
///
/// 由 [`start_engine`] 构造，在服务或管道服务器退出时依次停尾并收尾工作集/快照。
pub(crate) struct Engine {
    /// 受管卷共享注册表。
    pub volumes: Arc<VolumeRegistry>,
    /// 后台卷监管器（拥有全部追平线程及设备通知句柄）。
    pub supervisor: Supervisor,
    /// 后台磁盘快照持久化工作线程句柄。
    snapshot_worker: SnapshotWorker,
}

impl Engine {
    /// 优雅停止后台快照工作线程与全部卷追平线程，并在 3 秒硬预算内将脏卷快照快速原子刷盘。
    pub(crate) fn shutdown(self) {
        self.snapshot_worker.request_stop();
        self.supervisor.shutdown();
        let report = save_dirty_snapshots_with_budget(
            &self.volumes.current(),
            SHUTDOWN_SNAPSHOT_BUDGET,
            |state, cursor, index, cancel| {
                bootstrap::save_volume_snapshot_streaming(
                    state.volume_key,
                    cursor,
                    index,
                    FAST_COMPRESSION_LEVEL,
                    Some(cancel),
                )
            },
        );
        if report.saved > 0 || report.failed > 0 || report.timed_out > 0 {
            tracing::info!(
                saved = report.saved,
                skipped = report.skipped,
                failed = report.failed,
                timed_out = report.timed_out,
                "shutdown snapshot flush finished"
            );
        }
        self.snapshot_worker.join_if_finished();
    }
}

/// 枚举本机卷、先行加固守护进程快照目录并启动卷监管器（优先加载冷启快照并置为 `RecoveringSnapshot`，未命中快照则启动全量建库）。
///
/// 返回：已就绪的 [`Engine`]；若无任何固定 NTFS 卷或启动监管线程失败则返回错误。
pub(crate) fn start_engine() -> Result<Engine> {
    let listed = bootstrap::list_volumes()?;
    if !listed.iter().any(bootstrap::indexable) {
        bail!("no fixed NTFS volumes found");
    }
    // 必须在 Supervisor::spawn() 读取任何磁盘快照前加固 snapshots/ 目录，
    // 防止普通用户预创建目录/联接或写入未授权文件干扰冷启恢复。
    if let Err(e) = bootstrap::ensure_daemon_snapshot_dir() {
        tracing::warn!(
            error = %e,
            "could not harden daemon snapshot directory before startup; snapshots will require full scan fallback"
        );
    }
    let volumes = Arc::new(VolumeRegistry::default());
    let supervisor =
        Supervisor::spawn(volumes.clone(), &listed).context("starting volume supervisor")?;
    let snapshot_worker = SnapshotWorker::spawn(volumes.clone());
    Ok(Engine {
        volumes,
        supervisor,
        snapshot_worker,
    })
}

/// 为新发现卷初始化运行态：优先检查受信任快照路径并加载校验，命中时立即以 `RecoveringSnapshot` 发布。
fn build_initial_volume_state(vol: &VolumeInfo) -> VolumeState {
    let key = volume_key_from_guid(&vol.guid_path);
    build_initial_volume_state_from_path_with(
        vol,
        bootstrap::safe_snapshot_path_for_read(key),
        bootstrap::try_load_volume_snapshot,
    )
}

/// 基于已解析（或出错）的快照路径及可注入加载器构造新卷初始运行态（独立拆分以支持单元测试）。
///
/// 参数：`vol` 为卷信息；`snap_path_res` 为解析并预检后的快照路径结果；`load_snapshot` 为快照加载校验回调。
/// 返回：校验命中返回 `RecoveringSnapshot` 状态，否则返回 `Bootstrapping` 状态。
fn build_initial_volume_state_from_path_with<L>(
    vol: &VolumeInfo,
    snap_path_res: Result<PathBuf>,
    load_snapshot: L,
) -> VolumeState
where
    L: FnOnce(&std::path::Path, u64, &str) -> Option<(SyncCursor, filesearch_core::VolumeIndex)>,
{
    let key = volume_key_from_guid(&vol.guid_path);
    let prefix = vol.mounts.first().unwrap_or(&vol.guid_path).as_str();
    match snap_path_res {
        Ok(snap_path) => {
            let expected_serial = volume_serial_of(key);
            if let Some((_cursor, loaded_index)) =
                load_snapshot(&snap_path, expected_serial, prefix)
            {
                tracing::info!(
                    volume = prefix,
                    guid = %vol.guid_path,
                    entries = loaded_index.entry_count(),
                    "loaded disk snapshot; recovering via USN catch-up"
                );
                return VolumeState::from_recovered_snapshot(
                    vol.guid_path.clone(),
                    vol.mounts.clone(),
                    loaded_index,
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                volume = prefix,
                guid = %vol.guid_path,
                error = %e,
                "snapshot path validation failed; falling back to full MFT bootstrap"
            );
        }
    }
    VolumeState::found(vol.guid_path.clone(), vol.mounts.clone())
}

/// 后台异步磁盘快照持久化工作线程句柄。
struct SnapshotWorker {
    /// 通知工作线程退出主循环的停止标志。
    stop: Arc<AtomicBool>,
    /// 正在执行中的 `zstd` 压缩/写入协作取消标志，供停机快速中断。
    cancel: Arc<AtomicBool>,
    /// 后台工作线程 `JoinHandle`。
    join: Option<JoinHandle<()>>,
}

impl SnapshotWorker {
    /// 启动后台快照持久化工作线程（响应首次建库完成信号与周期/空闲脏阈值）。
    fn spawn(volumes: Arc<VolumeRegistry>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_cancel = cancel.clone();
        let join = std::thread::Builder::new()
            .name("hare-fs-snapshot".into())
            .spawn(move || {
                snapshot_worker_loop(&volumes, &thread_stop, &thread_cancel);
            })
            .map_err(|e| {
                tracing::warn!(error = %e, "could not start background snapshot worker");
                e
            })
            .ok();
        Self { stop, cancel, join }
    }

    /// 通知后台快照线程中止当前压缩/写入并退出。
    fn request_stop(&self) {
        self.cancel.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        crate::watch::wake_snapshot_worker();
    }

    /// 若后台工作线程已结束则安全回收句柄；若仍在内核 I/O 阻塞中则不拖延停机流程。
    fn join_if_finished(mut self) {
        if let Some(join) = self.join.take()
            && join.is_finished()
        {
            let _ = join.join();
        }
    }
}

/// 后台快照持久化主循环：即时响应首次全量完成信号，并按巡检周期评估 15 分钟 / 60 秒空闲脏阈值。
fn snapshot_worker_loop(volumes: &VolumeRegistry, stop: &AtomicBool, cancel: &AtomicBool) {
    let mut wake_seq = 0u64;
    let mut retry_after: HashMap<VolumeKey, Instant> = HashMap::new();
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let current = volumes.current();
        for state in current.iter() {
            if stop.load(Ordering::Acquire) || cancel.load(Ordering::Acquire) {
                return;
            }
            if retry_after
                .get(&state.volume_key)
                .is_some_and(|until| now < *until)
            {
                continue;
            }
            if !state.should_background_save(now) {
                continue;
            }
            match save_background_volume(state, cancel) {
                Ok(true) => {
                    retry_after.remove(&state.volume_key);
                    tracing::info!(
                        volume = %state.mount_prefix(),
                        "background disk snapshot saved"
                    );
                }
                Ok(false) => {}
                Err(e) => {
                    retry_after.insert(state.volume_key, Instant::now() + SNAPSHOT_ERROR_BACKOFF);
                    tracing::warn!(
                        volume = %state.mount_prefix(),
                        error = %e,
                        "background disk snapshot save failed; backing off"
                    );
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        crate::watch::wait_snapshot_wake(&mut wake_seq, SNAPSHOT_WORKER_POLL);
    }
}

/// 在极短只读锁内捕获在线后台保存所需的一致编码快照载荷，并立即释放读锁后再执行锁外流式压缩与写盘。
fn capture_background_snapshot_if_eligible(
    state: &VolumeState,
) -> Result<Option<(u64, u64, EncodedSnapshot)>> {
    let index = state.index.read();
    if !matches!(index.status(), VolumeStatus::InSync) {
        return Ok(None);
    }
    let Some(cursor @ SyncCursor::NtfsUsn { .. }) = index.cursor() else {
        return Ok(None);
    };
    if !state.should_background_save(Instant::now()) {
        return Ok(None);
    }
    let epoch = state.install_epoch();
    let deltas = state.dirty_deltas.load(Ordering::Acquire);
    let encoded = encode_snapshot(&cursor, &index).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(Some((epoch, deltas, encoded)))
}

/// 对单个卷执行在线后台异步（`zstd` 级别 3）快照保存；成功写入返回 `Ok(true)`。
///
/// 严格保持短读锁 `encode_snapshot` + 释放读锁 + 锁外流式压缩直写，绝不持读锁执行 `zstd`。
fn save_background_volume(state: &VolumeState, cancel: &AtomicBool) -> Result<bool> {
    let Some(_save_guard) = state.snapshot_save_lock.try_lock() else {
        return Ok(false);
    };
    let Some((epoch, deltas, encoded)) = capture_background_snapshot_if_eligible(state)? else {
        return Ok(false);
    };
    let saved = bootstrap::save_volume_snapshot_encoded(
        state.volume_key,
        &encoded,
        DEFAULT_COMPRESSION_LEVEL,
        Some(cancel),
    )?;
    if saved {
        state.mark_snapshot_saved(deltas, epoch, Instant::now());
    }
    Ok(saved)
}

/// 对单个已停尾卷执行停机全链路流式快照保存（持有单卷保存互斥锁并检查协作取消标志）。
///
/// 仅限 `Engine::shutdown` 在管道服务与所有追平线程均已停稳后调用，
/// 直接借用 `&VolumeIndex` 全链路零缓冲流式编码压缩，将关机落盘峰值额外内存压至 ~256 KiB。
fn save_shutdown_volume<W>(state: &VolumeState, cancel: &AtomicBool, write_fn: &W) -> Result<bool>
where
    W: Fn(&VolumeState, &SyncCursor, &filesearch_core::VolumeIndex, &AtomicBool) -> Result<bool>,
{
    if cancel.load(Ordering::Acquire) {
        return Ok(false);
    }
    let _save_guard = state.snapshot_save_lock.lock();
    if cancel.load(Ordering::Acquire) {
        return Ok(false);
    }
    let (epoch, deltas, saved) = {
        let index = state.index.read();
        if !matches!(index.status(), VolumeStatus::InSync) {
            return Ok(false);
        }
        let Some(cursor @ SyncCursor::NtfsUsn { .. }) = index.cursor() else {
            return Ok(false);
        };
        if !state.should_shutdown_save() || cancel.load(Ordering::Acquire) {
            return Ok(false);
        }
        let epoch = state.install_epoch();
        let deltas = state.dirty_deltas.load(Ordering::Acquire);
        let saved = write_fn(state, &cursor, &index, cancel)?;
        (epoch, deltas, saved)
    };
    if saved {
        state.mark_snapshot_saved(deltas, epoch, Instant::now());
    }
    Ok(saved)
}

/// 停机刷盘阶段各结果计数统计。
#[derive(Debug, Default, PartialEq, Eq)]
struct ShutdownSaveReport {
    /// 成功完成原子替换的卷数量。
    saved: usize,
    /// 因状态非 `InSync`、无脏增量或预算取消而跳过的卷数量。
    skipped: usize,
    /// 写入失败的卷数量。
    failed: usize,
    /// 超出总超时预算仍未完成而被中止/放弃的卷数量。
    timed_out: usize,
}

/// 在硬性总超时预算 `budget` 内对已停尾的脏卷并发执行全链路流式快速快照保存。
///
/// 无论底层压缩或磁盘 `sync_all` 是否卡顿，本函数均保证在 `budget` 到期后置位取消令牌并及时返回。
fn save_dirty_snapshots_with_budget<W>(
    volumes: &[Arc<VolumeState>],
    budget: Duration,
    write_fn: W,
) -> ShutdownSaveReport
where
    W: Fn(&VolumeState, &SyncCursor, &filesearch_core::VolumeIndex, &AtomicBool) -> Result<bool>
        + Send
        + Sync
        + 'static,
{
    let dirty_states: Vec<Arc<VolumeState>> = volumes
        .iter()
        .filter(|v| v.should_shutdown_save())
        .cloned()
        .collect();
    if dirty_states.is_empty() {
        return ShutdownSaveReport::default();
    }

    let deadline = Instant::now() + budget;
    let cancel = Arc::new(AtomicBool::new(false));
    let write_fn = Arc::new(write_fn);
    let (tx, rx) = mpsc::channel::<(String, Result<bool>)>();
    let mut pending = 0usize;
    let mut report = ShutdownSaveReport::default();

    for state in dirty_states {
        if Instant::now() >= deadline {
            cancel.store(true, Ordering::Release);
            report.timed_out += 1;
            continue;
        }
        let tx = tx.clone();
        let cancel = cancel.clone();
        let write_fn = write_fn.clone();
        let mount = state.mount_prefix().to_string();
        let thread_mount = mount.clone();
        match std::thread::Builder::new()
            .name(format!("hare-fs-shutdown-snap-{mount}"))
            .spawn(move || {
                let res = save_shutdown_volume(&state, &cancel, &*write_fn);
                let _ = tx.send((thread_mount, res));
            }) {
            Ok(_) => pending += 1,
            Err(e) => {
                report.failed += 1;
                tracing::warn!(
                    volume = %mount,
                    error = %e,
                    "failed to spawn shutdown snapshot thread"
                );
            }
        }
    }
    drop(tx);

    while pending > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            cancel.store(true, Ordering::Release);
            report.timed_out += pending;
            tracing::warn!(
                pending,
                budget_ms = budget.as_millis() as u64,
                "shutdown snapshot budget exhausted; cancelling remaining saves"
            );
            break;
        }
        match rx.recv_timeout(left) {
            Ok((mount, Ok(true))) => {
                pending -= 1;
                report.saved += 1;
                tracing::debug!(volume = %mount, "shutdown disk snapshot saved");
            }
            Ok((_mount, Ok(false))) => {
                pending -= 1;
                report.skipped += 1;
            }
            Ok((mount, Err(e))) => {
                pending -= 1;
                report.failed += 1;
                tracing::warn!(volume = %mount, error = %e, "shutdown disk snapshot save failed");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancel.store(true, Ordering::Release);
                report.timed_out += pending;
                tracing::warn!(
                    pending,
                    budget_ms = budget.as_millis() as u64,
                    "shutdown snapshot budget exhausted; cancelling remaining saves"
                );
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    report
}

/// 首次启动索引全部完成后执行的尽力而为内存修剪（或常驻锁定）。
///
/// 环境变量 `HARE_FS_PIN_WORKING_SET=1` 时尝试锁定工作集，否则先回收 `mimalloc` 闲置页再执行一次性修剪。
pub(crate) fn settle_working_set() {
    alloc::collect_allocator();
    let pin = std::env::var_os("HARE_FS_PIN_WORKING_SET").is_some_and(|v| v == "1");
    if pin {
        match filesearch_winfs::pin_working_set() {
            Ok(()) => tracing::info!("working set pinned (index kept resident)"),
            Err(e) => tracing::debug!(error = %e, "working set not pinned (best-effort)"),
        }
    } else {
        match filesearch_winfs::trim_working_set() {
            Ok(()) => tracing::info!("working set trimmed after startup indexing"),
            Err(e) => tracing::debug!(error = %e, "working set not trimmed (best-effort)"),
        }
    }
}

/// 单卷巡检裁决纯函数输出动作，仅限本文件 [`Supervised::scan`] 消费。
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// 状态正常或尚在合法等待期内，无需额外干预。
    Nothing,
    /// 重启线程已连续健康运行达标，退还重启预算配额。
    ResetBudget,
    /// 心跳/忙碌超时，认定可能阻塞在内核同步 I/O，执行 `CancelSynchronousIo`。
    CancelIo {
        /// 自上次有效打点或进入忙碌态以来的已持续秒数。
        stalled_secs: u64,
    },
    /// 追平线程已退出且仍在重启预算内，尝试重新拉起。
    Revive,
    /// 已耗尽 [`MAX_REVIVES`] 次重启预算，将卷状态标记为失败并停止监督。
    GiveUp,
    /// 只读快照卷追平线程正常退休，释放监管槽位。
    Release,
}

fn assess(
    pulse: Pulse,
    now: u64,
    revive_attempts: u32,
    proven_healthy: bool,
    snapshot_only: bool,
) -> Action {
    match pulse {
        Pulse::Retired if snapshot_only => Action::Release,
        Pulse::Retired => {
            if revive_attempts >= MAX_REVIVES {
                Action::GiveUp
            } else {
                Action::Revive
            }
        }
        Pulse::Busy(since) => {
            let stalled_secs = now.saturating_sub(since);
            if stalled_secs >= BUSY_STALL.as_secs() {
                Action::CancelIo { stalled_secs }
            } else {
                Action::Nothing
            }
        }
        Pulse::Beat(at) => {
            let stalled_secs = now.saturating_sub(at);
            if stalled_secs >= BEAT_STALL.as_secs() {
                Action::CancelIo { stalled_secs }
            } else if revive_attempts > 0 && proven_healthy {
                Action::ResetBudget
            } else {
                Action::Nothing
            }
        }
    }
}

fn accrue_health(prev: Option<u64>, pulse: Pulse, live: bool, now: u64) -> Option<u64> {
    match pulse {
        Pulse::Beat(at) if live && now.saturating_sub(at) < BEAT_FRESH.as_secs() => {
            Some(prev.unwrap_or(now))
        }
        _ => None,
    }
}

/// 卷枚举集合差分结果，仅限本文件 [`Fleet::reconcile`] 使用。
#[derive(Debug)]
struct VolumeChanges<'a> {
    /// 新发现且可索引（固定本地 NTFS）的卷列表。
    found: Vec<&'a VolumeInfo>,
    /// 已从系统中消失的已注册卷 GUID 路径列表。
    gone: Vec<&'a str>,
}

fn diff_volumes<'a>(indexed: &[&'a str], listed: &'a [VolumeInfo]) -> VolumeChanges<'a> {
    let is_listed = |guid: &str| listed.iter().any(|v| v.guid_path == guid);
    VolumeChanges {
        found: listed
            .iter()
            .filter(|v| !indexed.contains(&v.guid_path.as_str()) && bootstrap::indexable(v))
            .collect(),
        gone: indexed.iter().copied().filter(|g| !is_listed(g)).collect(),
    }
}

fn given_up(status: &VolumeStatus, snapshot_only: bool) -> Option<VolumeStatus> {
    if snapshot_only || matches!(status, VolumeStatus::Failed(_)) {
        return None;
    }
    let reason = match status {
        VolumeStatus::Bootstrapping | VolumeStatus::RecoveringSnapshot => {
            "never indexed: tail thread kept stopping"
        }
        VolumeStatus::InSync | VolumeStatus::Rescanning => {
            "tail thread kept dying; live updates stopped"
        }
        VolumeStatus::Failed(_) => return None,
    };
    Some(VolumeStatus::Failed(reason.to_string()))
}

/// 监管器内部停机与热插拔信号总线，仅限本文件多线程协调使用。
struct Signals {
    /// 受互斥锁与条件变量协同保护的信号队列与停止标志。
    state: Mutex<SignalState>,
    /// 状态变更唤醒条件变量。
    wake: Condvar,
}

/// [`Signals`] 内部受互斥锁保护的可变信号状态，仅限本文件使用。
#[derive(Default)]
struct SignalState {
    /// 是否已收到进程停机请求。
    stopped: bool,
    /// 是否已完成全部追平线程的停尾清理。
    tails_stopped: bool,
    /// 来自 Windows 设备事件回调的待处理移除通知队列。
    posted: Vec<Posted>,
}

/// 单条设备移除生命周期事件载荷，仅限本文件使用。
struct Removal {
    /// 目标卷 GUID 设备路径。
    guid: String,
    /// Windows 设备通知事件类型（请求弹出、取消弹出或已移除）。
    event: DeviceEvent,
}

/// 排队等待监管线程消费的设备移除通知及可选完成确认通道，仅限本文件使用。
struct Posted {
    /// 待处理的设备移除事件详情。
    removal: Removal,
    /// 针对 `QueryRemove` 的同步完成回执发送端；其余事件不等待句柄释放时为 `None`。
    done: Option<mpsc::SyncSender<()>>,
}

impl Signals {
    fn post(&self, guid: &str, event: DeviceEvent) {
        let (done, released) = match event {
            DeviceEvent::QueryRemove => {
                let (tx, rx) = mpsc::sync_channel(1);
                (Some(tx), Some(rx))
            }
            DeviceEvent::QueryRemoveFailed | DeviceEvent::Removed => (None, None),
        };
        {
            let mut state = self.state.lock();
            if state.stopped {
                if released.is_some() {
                    let until = Instant::now() + RELEASE_WAIT;
                    while !state.tails_stopped && Instant::now() < until {
                        self.wake.wait_until(&mut state, until);
                    }
                }
                return;
            }
            state.posted.push(Posted {
                removal: Removal {
                    guid: guid.to_owned(),
                    event,
                },
                done,
            });
        }
        self.wake.notify_all();
        if let Some(released) = released
            && let Err(mpsc::RecvTimeoutError::Timeout) = released.recv_timeout(RELEASE_WAIT)
        {
            tracing::warn!(
                guid,
                "volume was not released in time for removal; removal may fail"
            );
        }
    }

    fn wait(&self, until: Instant) -> Option<Vec<Posted>> {
        let mut state = self.state.lock();
        while !state.stopped && state.posted.is_empty() && Instant::now() < until {
            self.wake.wait_until(&mut state, until);
        }
        (!state.stopped).then(|| std::mem::take(&mut state.posted))
    }

    fn stopping(&self) -> bool {
        self.state.lock().stopped
    }

    fn hand_back(&self, rest: impl IntoIterator<Item = Posted>) {
        self.state.lock().posted.extend(rest);
    }

    fn tails_stopped(&self) {
        let mut state = self.state.lock();
        state.stopped = true;
        state.tails_stopped = true;
        state.posted.clear();
        drop(state);
        self.wake.notify_all();
    }
}

/// 多卷后台监管器实例。
///
/// 持有监管线程句柄与线程 I/O 取消句柄，并在退出时负责安全停止全部追平线程。
pub(crate) struct Supervisor {
    /// 监管器内部停机与热插拔信号总线。
    signals: Arc<Signals>,
    /// 后台监管线程 JoinHandle。
    join: JoinHandle<()>,
    /// 复制自监管线程的内核句柄，用于在异常阻塞时辅助取消同步 I/O。
    io: Option<filesearch_winfs::ThreadIoHandle>,
}

impl Supervisor {
    /// 启动卷监管线程并为初始列举到的固定 NTFS 卷启动追平线程。
    ///
    /// 参数：`volumes` 为共享卷注册表；`listed` 为启动阶段枚举到的卷列表。
    /// 返回：已运行的 [`Supervisor`]；仅当操作系统拒绝创建监管线程时返回 `Err`。
    pub(crate) fn spawn(
        volumes: Arc<VolumeRegistry>,
        listed: &[VolumeInfo],
    ) -> std::io::Result<Supervisor> {
        let signals = Arc::new(Signals {
            state: Mutex::new(SignalState::default()),
            wake: Condvar::new(),
        });
        let mut fleet = Fleet::new(volumes, signals.clone());
        fleet.starting = Some(Instant::now());
        fleet.reconcile(listed, Instant::now());
        let slot = Arc::new(Mutex::new(Some(fleet)));
        let thread_slot = slot.clone();
        let thread_signals = signals.clone();
        let (io_tx, io_rx) = std::sync::mpsc::sync_channel(1);
        match std::thread::Builder::new()
            .name("hare-fs-supervisor".into())
            .spawn(move || {
                let _ = io_tx.send(filesearch_winfs::current_thread_io_handle());
                let fleet = thread_slot
                    .lock()
                    .take()
                    .expect("supervisor fleet taken exactly once");
                supervise(fleet, &thread_signals);
            }) {
            Ok(join) => {
                let io = io_rx.recv().ok().and_then(Result::ok);
                if io.is_none() {
                    tracing::warn!(
                        "no real handle to supervisor thread; shutdown cannot cancel its I/O"
                    );
                }
                Ok(Supervisor { signals, join, io })
            }
            Err(e) => {
                if let Some(fleet) = slot.lock().take() {
                    fleet.stop_all();
                }
                Err(e)
            }
        }
    }

    /// 请求监管器停止并在有界超时内收尾全部卷追平线程（避免病态卷挂死停机）。
    pub(crate) fn shutdown(self) {
        self.signals.state.lock().stopped = true;
        self.signals.wake.notify_all();
        let deadline = Instant::now() + SUPERVISOR_JOIN_WAIT;
        while !self.join.is_finished() && Instant::now() < deadline {
            if let Some(io) = &self.io {
                let _ = filesearch_winfs::cancel_synchronous_io(io);
            }
            std::thread::sleep(TEARDOWN_POLL);
        }
        if self.join.is_finished() {
            let _ = self.join.join();
        } else {
            tracing::error!(
                "volume supervisor survived stop signal and I/O cancel; abandoning to process exit"
            );
        }
    }
}

type Listing = Result<Vec<VolumeInfo>, WinError>;

/// 监管器内部维护的受管卷运行群组状态，仅限本文件使用。
struct Fleet {
    /// 对外查询端共享的受管卷注册表。
    volumes: Arc<VolumeRegistry>,
    /// 当前活跃监督中的卷控制条目集合。
    supervised: Vec<Supervised>,
    /// 后台卷枚举线程的进行中结果通道与采样起始时刻；无进行中枚举时为 `None`。
    listing: Option<(mpsc::Receiver<Listing>, Instant)>,
    /// 启动期首轮建库耗时计量起点；全部非恢复卷就绪后置为 `None`。
    starting: Option<Instant>,
    /// 共享停机与设备通知信号总线。
    signals: Arc<Signals>,
    /// 正在经历安全弹出流程但尚未确认最终结果的卷表（按 GUID 索引）。
    removing: HashMap<String, Removing>,
    /// 最近刚确认移除的卷 GUID 及移除时刻，避免热枚举窗口立即误重建。
    removed: Vec<(String, Instant)>,
}

/// 正在等待弹出最终结果（成功或取消）的卷释放上下文，仅限本文件使用。
struct Removing {
    /// 为保持窗口消息/设备移除语义需暂留至移除确认后的设备通知句柄列表。
    notifications: Vec<DeviceNotification>,
    /// 进入弹出等待状态的起始时刻，用于超时回收。
    since: Instant,
}

impl Fleet {
    fn new(volumes: Arc<VolumeRegistry>, signals: Arc<Signals>) -> Fleet {
        Fleet {
            volumes,
            supervised: Vec::new(),
            listing: None,
            starting: None,
            signals,
            removing: HashMap::new(),
            removed: Vec::new(),
        }
    }

    fn reconcile(&mut self, listed: &[VolumeInfo], taken: Instant) {
        self.removed.retain(|(_, at)| *at > taken);
        let current = self.volumes.current();
        let indexed: Vec<&str> = current.iter().map(|v| v.guid.as_str()).collect();
        let changes = diff_volumes(&indexed, listed);
        for guid in changes.gone {
            if self.signals.stopping() {
                return;
            }
            self.remove(guid);
        }
        if self.signals.stopping() {
            return;
        }
        let to_start: Vec<&VolumeInfo> = changes
            .found
            .into_iter()
            .filter(|vol| {
                let guid = vol.guid_path.as_str();
                !self.removing.contains_key(guid) && !self.removed.iter().any(|(g, _)| g == guid)
            })
            .collect();
        if to_start.is_empty() {
            return;
        }
        // 串行加载多卷初始快照（并发度 = 1），避免多卷同时反序列化叠加启动峰值内存。
        let states: Vec<Arc<VolumeState>> = to_start
            .iter()
            .map(|vol| Arc::new(build_initial_volume_state(vol)))
            .collect();
        for state in states {
            tracing::info!(
                volume = %state.mount_prefix(),
                guid = %state.guid,
                status = ?state.status(),
                "volume found; starting tail"
            );
            self.volumes.add(state.clone());
            self.supervised
                .push(Supervised::start(state, self.signals.clone()));
        }
    }

    fn remove(&mut self, guid: &str) {
        retire(self.release(guid, "volume is gone; no longer indexed"));
    }

    fn release(&mut self, guid: &str, why: &str) -> Vec<DeviceNotification> {
        self.volumes.remove(guid);
        let Some(i) = self.supervised.iter().position(|s| s.state.guid == guid) else {
            tracing::info!(guid, "{why}");
            return Vec::new();
        };
        let gone = self.supervised.swap_remove(i);
        tracing::info!(volume = %gone.state.mount_prefix(), guid, "{why}");
        let (tails, notifications) = gone.into_parts(Instant::now() + PENDING_DRAIN_WAIT);
        stop_tails(tails);
        notifications
    }

    fn act_on(&mut self, posted: Vec<Posted>) -> Option<bool> {
        let mut relist = false;
        let mut posted = posted.into_iter();
        while let Some(p) = posted.next() {
            if self.signals.stopping() {
                self.signals.hand_back(std::iter::once(p).chain(posted));
                return None;
            }
            relist |= self.on_removal(p.removal);
            if let Some(done) = p.done {
                let _ = done.send(());
            }
        }
        (!self.signals.stopping()).then_some(relist)
    }

    fn on_removal(&mut self, removal: Removal) -> bool {
        let Removal { guid, event } = removal;
        let indexed = self.volumes.current().iter().any(|v| v.guid == guid);
        match event {
            DeviceEvent::QueryRemove => {
                let notifications = if indexed {
                    self.release(&guid, "volume is being removed; releasing handle")
                } else {
                    Vec::new()
                };
                self.removing
                    .entry(guid)
                    .or_insert_with(|| Removing {
                        notifications: Vec::new(),
                        since: Instant::now(),
                    })
                    .notifications
                    .extend(notifications);
                false
            }
            DeviceEvent::QueryRemoveFailed => {
                let Some(removing) = self.removing.remove(&guid) else {
                    return false;
                };
                tracing::info!(guid, "volume removal did not happen; indexing it again");
                retire(removing.notifications);
                true
            }
            DeviceEvent::Removed => {
                let mut notifications = if indexed {
                    self.release(&guid, "volume removed; no longer indexed")
                } else {
                    Vec::new()
                };
                if let Some(removing) = self.removing.remove(&guid) {
                    tracing::info!(guid, "volume removed");
                    notifications.extend(removing.notifications);
                }
                retire(notifications);
                self.removed.retain(|(g, _)| *g != guid);
                self.removed.push((guid, Instant::now()));
                false
            }
        }
    }

    fn expire_removing(&mut self) {
        let expired: Vec<String> = self
            .removing
            .iter()
            .filter(|(_, r)| r.since.elapsed() >= REMOVAL_OUTCOME_WAIT)
            .map(|(guid, _)| guid.clone())
            .collect();
        for guid in expired {
            if let Some(removing) = self.removing.remove(&guid) {
                tracing::warn!(guid, "removal outcome timed out; rediscovering volume");
                retire(removing.notifications);
            }
        }
    }

    fn discover(&mut self) {
        let (rx, taken) = match self.listing.take() {
            Some(listing) => listing,
            None => {
                let (tx, rx) = mpsc::sync_channel(1);
                let taken = Instant::now();
                let spawned = std::thread::Builder::new()
                    .name("hare-fs-listing".into())
                    .spawn(move || {
                        let _ = tx.send(filesearch_winfs::enumerate_volumes());
                    });
                if let Err(e) = spawned {
                    tracing::warn!(error = %e, "could not start volume listing thread");
                    return;
                }
                (rx, taken)
            }
        };
        match rx.recv_timeout(LISTING_WAIT) {
            Ok(Ok(listed)) => self.reconcile(&listed, taken),
            Ok(Err(e)) => tracing::warn!(error = %e, "could not list volumes; retrying later"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tracing::debug!("listing volumes is slow; reconciling on later scan");
                self.listing = Some((rx, taken));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
        }
    }

    fn settle_once_indexed(&mut self) {
        let Some(started) = self.starting else {
            return;
        };
        let volumes = self.volumes.current();
        if volumes.iter().any(|v| {
            matches!(
                v.status(),
                VolumeStatus::Bootstrapping | VolumeStatus::RecoveringSnapshot
            )
        }) {
            return;
        }
        let entries: u64 = volumes.iter().map(|v| v.index.read().entry_count()).sum();
        tracing::info!(
            entries,
            volumes = volumes.len(),
            elapsed_s = started.elapsed().as_secs_f64(),
            "startup indexing finished"
        );
        settle_working_set();
        self.starting = None;
    }

    fn stop_all(self) {
        let deadline = Instant::now() + PENDING_DRAIN_WAIT;
        let (tails, notifications): (Vec<_>, Vec<_>) = self
            .supervised
            .into_iter()
            .map(|s| s.into_parts(deadline))
            .unzip();
        stop_tails(tails.into_iter().flatten().collect());
        self.signals.tails_stopped();
        drop(notifications);
        drop(self.removing);
    }
}

fn retire(notifications: Vec<DeviceNotification>) {
    if notifications.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("hare-fs-unregister".into())
        .spawn(move || drop(notifications));
}

/// 单卷启动/重启成功后的线程与设备通知句柄包，仅限本文件使用。
struct Started {
    /// 已启动的卷 USN 追平线程句柄。
    tail: TailHandle,
    /// 注册成功的设备移除监听句柄；注册失败或不支持时为 `None`。
    notification: Option<DeviceNotification>,
}

/// 单个受监管卷的巡检与重启状态机条目，仅限本文件使用。
struct Supervised {
    /// 关联卷的共享运行态。
    state: Arc<VolumeState>,
    /// 当前存活的追平线程句柄；尚未就绪或等待重启时为 `None`。
    tail: Option<TailHandle>,
    /// 当前持有的设备移除监听句柄；未注册或已释放时为 `None`。
    notification: Option<DeviceNotification>,
    /// 共享信号总线引用，用于在重启后重新绑定设备通知回调。
    signals: Arc<Signals>,
    /// 连续重启尝试次数，达到 [`MAX_REVIVES`] 后放弃恢复。
    revive_attempts: u32,
    /// 重启后开始连续稳定心跳的起始唤醒时刻；尚在重试或掉线中为 `None`。
    beating_since: Option<u64>,
    /// 正在异步打开卷并启动追平线程中的挂起句柄；无进行中启动时为 `None`。
    pending: Option<PendingRevival>,
}

/// 正在异步打开卷句柄并启动追平线程的任务追踪结构，仅限本文件使用。
struct PendingRevival {
    /// 启动工作线程的结果回传通道。
    rx: mpsc::Receiver<std::io::Result<Started>>,
    /// 启动工作线程的同步内核句柄；用于卡死时强制取消底层 I/O，未获取时为 `None`。
    io: Option<filesearch_winfs::ThreadIoHandle>,
    /// 启动工作线程 JoinHandle。
    worker: JoinHandle<()>,
    /// 标记是否已记录过本次打开阻塞告警，防止每次巡检重复打印日志。
    reported_blocked: bool,
}

fn supervise(mut fleet: Fleet, signals: &Signals) {
    let scanning = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scan_loop(&mut fleet, signals);
    }));
    if scanning.is_err() {
        tracing::error!(
            "volume supervisor panicked; tails keep running until shutdown without stall rescue"
        );
        while signals.wait(Instant::now() + SCAN_INTERVAL).is_some() {}
    }
    fleet.stop_all();
}

fn drain_pending(pending: PendingRevival, mount: &str, deadline: Instant) -> Option<Started> {
    if let Some(io) = &pending.io {
        let _ = filesearch_winfs::cancel_synchronous_io(io);
    }
    let grace = deadline.saturating_duration_since(Instant::now());
    match pending.rx.recv_timeout(grace) {
        Ok(outcome) => {
            let _ = pending.worker.join();
            outcome.ok()
        }
        Err(_) => {
            tracing::warn!(
                volume = %mount,
                "a tail start is still blocked; abandoning it"
            );
            None
        }
    }
}

fn scan_loop(fleet: &mut Fleet, signals: &Signals) {
    let mut next_scan = Instant::now() + SCAN_INTERVAL;
    loop {
        let Some(posted) = signals.wait(next_scan) else {
            return;
        };
        let Some(relist) = fleet.act_on(posted) else {
            return;
        };
        if relist {
            fleet.discover();
            next_scan = Instant::now() + SCAN_INTERVAL;
        }
        if Instant::now() < next_scan {
            continue;
        }
        let now = awake_secs();
        let supervised = &mut fleet.supervised;
        let mut i = 0;
        while i < supervised.len() {
            if supervised[i].scan(now) {
                i += 1;
                continue;
            }
            let done = supervised.swap_remove(i);
            retire(done.notification.into_iter().collect());
            if let Some(tail) = done.tail {
                tail.shutdown();
            }
        }
        fleet.expire_removing();
        fleet.discover();
        fleet.settle_once_indexed();
        next_scan = Instant::now() + SCAN_INTERVAL;
    }
}

fn stop_tails(mut tails: Vec<TailHandle>) {
    for t in &tails {
        t.signal_stop();
    }
    let deadline = Instant::now() + TEARDOWN_WAIT;
    let mut grace = true;
    loop {
        let mut i = 0;
        while i < tails.len() {
            if tails[i].is_finished() {
                tails.swap_remove(i).shutdown();
            } else {
                i += 1;
            }
        }
        if tails.is_empty() {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        if !grace {
            for t in &tails {
                let _ = filesearch_winfs::cancel_synchronous_io(&t.io_handle);
            }
        }
        grace = false;
        std::thread::sleep(TEARDOWN_POLL);
    }
    for t in tails {
        tracing::error!(
            volume = %t.mount,
            thread_id = t.io_handle.thread_id,
            "tail thread survived stop flag and I/O cancels; abandoning to process exit"
        );
        drop(t);
    }
}

impl Supervised {
    fn start(state: Arc<VolumeState>, signals: Arc<Signals>) -> Supervised {
        let mut supervised = Supervised {
            state,
            tail: None,
            notification: None,
            signals,
            revive_attempts: 0,
            beating_since: None,
            pending: None,
        };
        supervised.launch();
        supervised
    }

    fn into_parts(self, deadline: Instant) -> (Vec<TailHandle>, Vec<DeviceNotification>) {
        let mut tails = Vec::new();
        let mut notifications = Vec::new();
        if let Some(pending) = self.pending
            && let Some(fresh) = drain_pending(pending, self.state.mount_prefix(), deadline)
        {
            tails.push(fresh.tail);
            notifications.extend(fresh.notification);
        }
        tails.extend(self.tail);
        notifications.extend(self.notification);
        (tails, notifications)
    }

    fn scan(&mut self, now: u64) -> bool {
        if self.pending.is_some() {
            self.poll_revival();
            return true;
        }
        let pulse = self
            .tail
            .as_ref()
            .map_or(Pulse::Retired, |t| t.pulse.load());
        let snapshot_only =
            pulse == Pulse::Retired && self.state.snapshot_only.load(Ordering::Acquire);
        if self.revive_attempts > 0 {
            let live = matches!(self.state.status(), VolumeStatus::InSync)
                && !self.state.snapshot_only.load(Ordering::Acquire);
            self.beating_since = accrue_health(self.beating_since, pulse, live, now);
        }
        let proven_healthy = self
            .beating_since
            .is_some_and(|since| now.saturating_sub(since) >= HEALTHY_AFTER.as_secs());
        match assess(
            pulse,
            now,
            self.revive_attempts,
            proven_healthy,
            snapshot_only,
        ) {
            Action::Nothing => true,
            Action::ResetBudget => {
                tracing::debug!(
                    volume = %self.state.mount_prefix(),
                    "revived tail stayed healthy; revival budget refunded"
                );
                self.revive_attempts = 0;
                self.beating_since = None;
                true
            }
            Action::CancelIo { stalled_secs } => {
                if let Some(tail) = &self.tail {
                    cancel_stuck_io(tail, stalled_secs);
                }
                true
            }
            Action::Revive => {
                self.launch_revival();
                true
            }
            Action::GiveUp => {
                self.give_up();
                false
            }
            Action::Release => {
                tracing::debug!(
                    volume = %self.state.mount_prefix(),
                    "tail stopped on snapshot-only volume; nothing to revive"
                );
                false
            }
        }
    }

    fn launch_revival(&mut self) {
        self.revive_attempts += 1;
        self.beating_since = None;
        if matches!(self.state.status(), VolumeStatus::InSync) {
            self.state.set_status(VolumeStatus::Rescanning);
        }
        tracing::warn!(
            volume = %self.state.mount_prefix(),
            attempt = self.revive_attempts,
            budget = MAX_REVIVES,
            "restarting volume tail"
        );
        self.launch();
    }

    fn launch(&mut self) {
        let state = self.state.clone();
        let signals = self.signals.clone();
        let (io_tx, io_rx) = mpsc::sync_channel(1);
        let (result_tx, result_rx) = mpsc::sync_channel(0);
        let spawned = std::thread::Builder::new()
            .name(format!("hare-fs-start-{}", self.state.mount_prefix()))
            .spawn(move || {
                let _ = io_tx.send(filesearch_winfs::current_thread_io_handle());
                let outcome = filesearch_winfs::open_volume(&state.guid)
                    .map_err(|e| std::io::Error::other(format!("opening volume: {e}")))
                    .and_then(|handle| {
                        let notification = watch_removal(&handle, &state, signals);
                        tail::spawn(state.clone(), handle)
                            .map(|tail| Started { tail, notification })
                    });
                if let Err(e) = &outcome
                    && !state.indexed.load(Ordering::Acquire)
                {
                    state.set_status(VolumeStatus::Failed(e.to_string()));
                }
                if let Err(returned) = result_tx.send(outcome)
                    && let Ok(started) = returned.0
                {
                    started.tail.shutdown();
                }
            });
        match spawned {
            Ok(worker) => {
                let io = io_rx.recv().ok().and_then(Result::ok);
                self.pending = Some(PendingRevival {
                    rx: result_rx,
                    io,
                    worker,
                    reported_blocked: false,
                });
            }
            Err(e) => {
                tracing::error!(
                    volume = %self.state.mount_prefix(),
                    error = %e,
                    "could not start volume worker thread"
                );
            }
        }
    }

    fn poll_revival(&mut self) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        match pending.rx.try_recv() {
            Ok(outcome) => {
                let pending = self.pending.take().expect("pending checked above");
                let _ = pending.worker.join();
                match outcome {
                    Ok(Started { tail, notification }) => {
                        tracing::info!(volume = %tail.mount, "tail started");
                        if let Some(old) = self.tail.replace(tail) {
                            old.shutdown();
                        }
                        if let Some(old) = std::mem::replace(&mut self.notification, notification) {
                            retire(vec![old]);
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            volume = %self.state.mount_prefix(),
                            error = %e,
                            "starting tail failed; retrying next scan while budget lasts"
                        );
                        if !self.state.indexed.load(Ordering::Acquire) {
                            self.state.set_status(VolumeStatus::Failed(e.to_string()));
                        }
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                if !pending.reported_blocked {
                    tracing::warn!(
                        volume = %self.state.mount_prefix(),
                        "starting tail is blocked opening volume; cancelling I/O"
                    );
                    pending.reported_blocked = true;
                }
                if let Some(io) = &pending.io {
                    let _ = filesearch_winfs::cancel_synchronous_io(io);
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let pending = self.pending.take().expect("pending checked above");
                let _ = pending.worker.join();
                tracing::error!(
                    volume = %self.state.mount_prefix(),
                    "volume start worker exited without reporting"
                );
            }
        }
    }

    fn give_up(&self) {
        tracing::error!(
            volume = %self.state.mount_prefix(),
            attempts = self.revive_attempts,
            "volume tail keeps failing; giving up until volume reattaches or daemon restarts"
        );
        let status = self.state.status();
        let snapshot_only = self.state.snapshot_only.load(Ordering::Acquire);
        if let Some(failed) = given_up(&status, snapshot_only) {
            self.state.set_status(failed);
        }
    }
}

fn watch_removal(
    handle: &filesearch_winfs::VolumeHandle,
    state: &VolumeState,
    signals: Arc<Signals>,
) -> Option<DeviceNotification> {
    let guid = state.guid.clone();
    match DeviceNotification::register(handle, move |event| signals.post(&guid, event)) {
        Ok(notification) => Some(notification),
        Err(e) => {
            tracing::warn!(
                volume = %state.mount_prefix(),
                error = %e,
                "cannot register volume removal notification"
            );
            None
        }
    }
}

fn cancel_stuck_io(tail: &TailHandle, stalled_secs: u64) {
    tracing::error!(
        volume = %tail.mount,
        stalled_secs,
        thread_id = tail.io_handle.thread_id,
        "tail heartbeat stalled; cancelling synchronous I/O"
    );
    match filesearch_winfs::cancel_synchronous_io(&tail.io_handle) {
        Ok(true) => tracing::warn!(volume = %tail.mount, "cancelled stuck journal I/O"),
        Ok(false) => {
            tracing::warn!(volume = %tail.mount, "tail stalled but not in cancellable wait")
        }
        Err(e) => tracing::error!(volume = %tail.mount, error = %e, "cancelling I/O failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 86_400;
    const C: &str = r"\\?\Volume{0000000c-0000-0000-0000-000000000000}\";
    const D: &str = r"\\?\Volume{0000000d-0000-0000-0000-000000000000}\";
    const STICK: &str = r"\\?\Volume{00000005-0000-0000-0000-000000000000}\";

    fn listed(guid: &str, is_fixed: bool, is_ntfs: bool) -> VolumeInfo {
        VolumeInfo {
            guid_path: guid.into(),
            mounts: Vec::new(),
            is_fixed,
            is_ntfs,
        }
    }

    #[test]
    fn stall_and_revive_thresholds_stay_consistent() {
        assert!(BEAT_STALL > crate::tail::_pin_retry_backoff_max() + SCAN_INTERVAL);
        assert!(BEAT_FRESH >= SCAN_INTERVAL && BEAT_FRESH < BEAT_STALL);
        assert!(BUSY_STALL > BEAT_STALL);
    }

    #[test]
    fn assess_decides_cancel_revive_release_and_reset() {
        assert_eq!(
            assess(Pulse::Beat(NOW - 10), NOW, 0, false, false),
            Action::Nothing
        );
        assert_eq!(
            assess(
                Pulse::Beat(NOW - BEAT_STALL.as_secs()),
                NOW,
                0,
                false,
                false
            ),
            Action::CancelIo {
                stalled_secs: BEAT_STALL.as_secs()
            }
        );
        assert_eq!(
            assess(Pulse::Beat(NOW - 5), NOW, 1, true, false),
            Action::ResetBudget
        );
        assert_eq!(assess(Pulse::Retired, NOW, 0, false, false), Action::Revive);
        assert_eq!(
            assess(Pulse::Retired, NOW, MAX_REVIVES, false, false),
            Action::GiveUp
        );
        assert_eq!(assess(Pulse::Retired, NOW, 0, false, true), Action::Release);
    }

    #[test]
    fn accrue_health_requires_fresh_beat_and_insync_status() {
        let fresh = Pulse::Beat(NOW - 5);
        assert_eq!(accrue_health(None, fresh, true, NOW), Some(NOW));
        assert_eq!(
            accrue_health(Some(NOW - 100), fresh, true, NOW),
            Some(NOW - 100)
        );
        assert_eq!(accrue_health(Some(NOW - 100), fresh, false, NOW), None);
        assert_eq!(
            accrue_health(
                Some(NOW - 100),
                Pulse::Beat(NOW - BEAT_FRESH.as_secs()),
                true,
                NOW
            ),
            None
        );
    }

    #[test]
    fn diff_volumes_adds_new_fixed_ntfs_and_removes_missing() {
        let current = vec![
            listed(C, true, true),
            listed(D, true, true),
            listed(STICK, false, true),
        ];
        let changes = diff_volumes(&[C, r"\\?\Volume{gone}\"], &current);
        assert_eq!(changes.gone, vec![r"\\?\Volume{gone}\"]);
        assert_eq!(
            changes
                .found
                .iter()
                .map(|v| v.guid_path.as_str())
                .collect::<Vec<_>>(),
            vec![D]
        );
    }

    #[test]
    fn given_up_preserves_snapshot_only_and_existing_failed_reason() {
        assert_eq!(given_up(&VolumeStatus::InSync, true), None);
        assert_eq!(given_up(&VolumeStatus::Failed("io".into()), false), None);
        assert!(matches!(
            given_up(&VolumeStatus::Bootstrapping, false),
            Some(VolumeStatus::Failed(_))
        ));
    }

    #[test]
    fn startup_snapshot_load_publishes_recovering_and_deletes_corrupt() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("hare-fs-sup-snap-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let vol = listed(C, true, true);
        let key = volume_key_from_guid(&vol.guid_path);
        let snap_path = bootstrap::snapshot_path_in(&dir, key);

        // 1. 合法快照冷启加载后立即处于 RecoveringSnapshot（incomplete = true）
        let mut idx = filesearch_core::VolumeIndex::new(
            filesearch_core::index::NTFS_ROOT_FRN,
            filesearch_core::index::FrnMap::sparse(),
        );
        idx.set_mount_prefix(r"C:\");
        let cursor = SyncCursor::NtfsUsn {
            volume_serial: volume_serial_of(key),
            journal_id: 55,
            next_usn: 8192,
        };
        idx.set_cursor(Some(cursor));
        idx.set_status(VolumeStatus::InSync);
        filesearch_core::snapshot::save_atomic(&snap_path, &cursor, &idx).expect("save snapshot");

        // 1. 非特权属主快照拒绝加载且不删除，回退 Bootstrapping
        let rejected =
            build_initial_volume_state_from_path_with(&vol, Ok(snap_path.clone()), |p, s, m| {
                bootstrap::try_load_volume_snapshot_with(p, s, m, |_| Ok(false))
            });
        assert_eq!(rejected.status(), VolumeStatus::Bootstrapping);
        assert!(
            snap_path.exists(),
            "unprivileged snapshot must not be deleted"
        );

        // 2. 特权属主合法快照冷启加载后立即处于 RecoveringSnapshot（incomplete = true）
        let state =
            build_initial_volume_state_from_path_with(&vol, Ok(snap_path.clone()), |p, s, m| {
                bootstrap::try_load_volume_snapshot_with(p, s, m, |_| Ok(true))
            });
        assert_eq!(state.status(), VolumeStatus::RecoveringSnapshot);
        assert!(state.index.read().is_incomplete());
        assert_eq!(state.index.read().cursor(), Some(cursor));

        // 3. 特权属主损坏快照自动删除并回退 Bootstrapping
        std::fs::write(&snap_path, b"corrupted-payload").expect("write corrupt");
        let fallback =
            build_initial_volume_state_from_path_with(&vol, Ok(snap_path.clone()), |p, s, m| {
                bootstrap::try_load_volume_snapshot_with(p, s, m, |_| Ok(true))
            });
        assert_eq!(fallback.status(), VolumeStatus::Bootstrapping);
        assert!(!snap_path.exists(), "corrupt snapshot must be removed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_snapshot_save_honors_timeout_budget_and_persists_dirty_volumes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hare-fs-sup-shutdown-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let make_state = |guid: &str, mount: &str, journal_id: u64| {
            let state = Arc::new(VolumeState::found(
                guid.to_string(),
                vec![mount.to_string()],
            ));
            let mut idx = filesearch_core::VolumeIndex::new(
                filesearch_core::index::NTFS_ROOT_FRN,
                filesearch_core::index::FrnMap::sparse(),
            );
            idx.set_mount_prefix(mount);
            idx.set_status(VolumeStatus::InSync);
            idx.set_cursor(Some(SyncCursor::NtfsUsn {
                volume_serial: volume_serial_of(state.volume_key),
                journal_id,
                next_usn: 4096,
            }));
            *state.index.write() = idx;
            state.indexed.store(true, Ordering::Release);
            state.mark_initial_snapshot_needed();
            state
        };

        // 1. 正常脏卷在预算内完成全链路流式持久化并清除待存状态
        let fast_state = make_state(C, r"C:\", 10);
        let dir_fast = dir.clone();
        let report_fast = save_dirty_snapshots_with_budget(
            std::slice::from_ref(&fast_state),
            Duration::from_secs(3),
            move |state, cursor, index, cancel| {
                let path = bootstrap::snapshot_path_in(&dir_fast, state.volume_key);
                filesearch_core::snapshot::save_streaming_atomic(
                    &path,
                    cursor,
                    index,
                    FAST_COMPRESSION_LEVEL,
                    Some(cancel),
                )
                .map_err(|e| anyhow::anyhow!("{e}"))
            },
        );
        assert_eq!(
            report_fast,
            ShutdownSaveReport {
                saved: 1,
                skipped: 0,
                failed: 0,
                timed_out: 0,
            }
        );
        assert!(!fast_state.should_shutdown_save());
        let saved_path = bootstrap::snapshot_path_in(&dir, fast_state.volume_key);
        let (loaded_cursor, _) = filesearch_core::snapshot::load_verified(
            &saved_path,
            bootstrap::MAX_SNAPSHOT_FILE_BYTES,
        )
        .expect("saved shutdown snapshot must verify");
        assert!(matches!(
            loaded_cursor,
            SyncCursor::NtfsUsn {
                journal_id: 10,
                next_usn: 4096,
                ..
            }
        ));

        // 2. 慢盘超预算：严格在预算边界取消并返回，绝不无限阻塞停机
        let slow_state = make_state(D, r"D:\", 20);
        let started = Instant::now();
        let report_slow = save_dirty_snapshots_with_budget(
            std::slice::from_ref(&slow_state),
            Duration::from_millis(80),
            |_state, _cursor, _index, cancel| {
                let wait_until = Instant::now() + Duration::from_millis(600);
                while Instant::now() < wait_until {
                    if cancel.load(Ordering::Acquire) {
                        return Ok(false);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(true)
            },
        );
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(400), "elapsed={elapsed:?}");
        assert_eq!(report_slow.timed_out, 1);
        assert_eq!(report_slow.saved, 0);
        assert!(slow_state.should_shutdown_save());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
