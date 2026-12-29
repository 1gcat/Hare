// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 单卷 USN 变更日志实时追平线程（含冷启磁盘快照恢复与 USN 追平、线程存活脉冲、硬链接全集对账、锁外元数据刷新与有界自愈重扫）。
//!
//! 每个卷由一个独立 OS 线程驱动：优先基于监管器冷启加载的校验快照从保存的 USN 游标追平离线增量，
//! 若快照缺失、损坏或日志已回卷则执行全量引导构建，随后持续消费增量记录并在短写锁内提交至 [`VolumeState`]。

use std::collections::hash_map::Entry;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use filesearch_core::index::{LinkTarget, Room, StatInfo, VolumeIndex, WtfName};
use filesearch_core::query::resolve_scope;
use filesearch_core::source::{SyncCursor, VolumeStatus};
use filesearch_core::types::Frn;
use filesearch_core::usn::record::{
    USN_REASON_BASIC_INFO_CHANGE, USN_REASON_CLOSE, USN_REASON_DATA_EXTEND,
    USN_REASON_DATA_OVERWRITE, USN_REASON_DATA_TRUNCATION, USN_REASON_FILE_CREATE,
    USN_REASON_FILE_DELETE, USN_REASON_HARD_LINK_CHANGE, USN_REASON_RENAME_NEW_NAME,
    USN_REASON_RENAME_OLD_NAME,
};
use filesearch_core::usn::{RescanReason, walk_journal_buffer};
use filesearch_winfs::{
    ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
    JournalInfo, VolumeHandle, read_usn_journal, stat_file,
};
use parking_lot::{Condvar, Mutex};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::alloc;
use crate::bootstrap::{self, BuiltIndex, JournalSetup};
use crate::volume_state::{VolumeState, volume_serial_of};

/// 脉冲原子字最高两位标签移位（用于区分 Beat / Busy / Retired）。
const TAG_SHIFT: u32 = 62;
/// 脉冲原子字低 62 位唤醒秒数掩码。
const SECS_MASK: u64 = (1 << TAG_SHIFT) - 1;
const TAG_BEAT: u64 = 0;
const TAG_BUSY: u64 = 1;
const TAG_RETIRED: u64 = 2;

/// 向内核订阅的 USN 变更原因掩码（覆盖名称、硬链接、文件大小与时间戳变更）。
const REASON_MASK: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_HARD_LINK_CHANGE
    | USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_CLOSE;

/// 单次 USN 日志读取缓冲区尺寸（512 KiB）。
const READ_BUFFER_BYTES: usize = 512 * 1024;
/// 日志已追平时的空闲轮询退避起点（活动期保持 50 ms 低延迟）。
const IDLE_POLL_MIN: Duration = Duration::from_millis(50);
/// 连续空读后的空闲轮询退避上限（500 ms），减少静默卷周期性无效 syscall 唤醒 CPU。
const IDLE_POLL_MAX: Duration = Duration::from_millis(500);
/// 连续读取日志失败超过该阈值后，将卷状态降级为 `Rescanning`（诚实标记索引滞后）。
const DEGRADE_AFTER: Duration = Duration::from_secs(5);
/// 连续读取日志失败超过该阈值后，停止重试旧游标并触发一次有界全量重扫。
const ESCALATE_AFTER: Duration = Duration::from_secs(30);
/// 读取失败指数退避下限。
const RETRY_BACKOFF_MIN: Duration = Duration::from_millis(500);
/// 读取失败指数退避上限（监管器的失活超时须显著高于此值）。
pub(crate) const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// 重扫等待暂时不可用日志时的最大退避间隔。
const JOURNAL_WAIT_MAX: Duration = Duration::from_secs(5 * 60);
/// 连续重扫次数风暴熔断上限（一旦处理到健康批次即清零）。
const MAX_RESCANS: u32 = 3;

/// 追平线程向监管器上报的单次存活观测状态。
///
/// 由 [`TailPulse::load`] 解码返回，供 `supervisor` 裁决正常、忙碌还是卡死/已退出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pulse {
    /// 追平循环正常运转，携带最近一次打点的系统累计唤醒秒数。
    Beat(u64),
    /// 线程正在执行合法的长耗时操作（全量 MFT 重建），携带进入忙碌时的唤醒秒数。
    Busy(u64),
    /// 线程已退出（正常结束、放弃重试或 panic 展开），不会自行恢复。
    Retired,
}

/// 打包为单字 `AtomicU64` 的追平线程存活脉冲，确保状态标签与唤醒秒数无撕裂原子读取。
///
/// 由 `tail` 写入，由 `supervisor` 只读巡检。
pub(crate) struct TailPulse(
    /// 高 2 位存储状态标签，低 62 位存储 `awake_secs()` 时间戳。
    AtomicU64,
);

impl TailPulse {
    /// 创建一个从当前时刻开始正常心跳的脉冲实例。
    pub(crate) fn new() -> Self {
        Self(AtomicU64::new(pack(TAG_BEAT, awake_secs())))
    }

    /// 刷新正常心跳时间戳（每轮追平循环调用一次）。
    pub(crate) fn beat(&self) {
        self.0
            .store(pack(TAG_BEAT, awake_secs()), Ordering::Relaxed);
    }

    /// 原子读取并解码当前脉冲状态。
    pub(crate) fn load(&self) -> Pulse {
        let word = self.0.load(Ordering::Relaxed);
        let secs = word & SECS_MASK;
        match word >> TAG_SHIFT {
            TAG_BUSY => Pulse::Busy(secs),
            TAG_RETIRED => Pulse::Retired,
            _ => Pulse::Beat(secs),
        }
    }

    /// 进入忙碌区间并返回一个 Drop 守卫；守卫析构时自动恢复最新心跳。
    pub(crate) fn busy_scope(&self) -> BusyGuard<'_> {
        self.0
            .store(pack(TAG_BUSY, awake_secs()), Ordering::Relaxed);
        BusyGuard(self)
    }

    /// 返回一个 Drop 守卫，确保函数无论正常返回还是 panic 展开都发布 `Pulse::Retired`。
    pub(crate) fn retire_on_drop(&self) -> RetireGuard<'_> {
        RetireGuard(self)
    }
}

/// 忙碌作用域守卫，析构时将脉冲恢复为当前时刻的 [`Pulse::Beat`]。
pub(crate) struct BusyGuard<'a>(
    /// 关联的线程存活脉冲引用。
    &'a TailPulse,
);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.beat();
    }
}

/// 退出发布守卫，析构时原子写入 [`Pulse::Retired`]。
pub(crate) struct RetireGuard<'a>(
    /// 关联的线程存活脉冲引用。
    &'a TailPulse,
);

impl Drop for RetireGuard<'_> {
    fn drop(&mut self) {
        self.0.0.store(pack(TAG_RETIRED, 0), Ordering::Relaxed);
    }
}

fn pack(tag: u64, secs: u64) -> u64 {
    (tag << TAG_SHIFT) | (secs & SECS_MASK)
}

/// 读取系统自开机以来的累计活跃唤醒秒数（排除休眠与时钟跳变影响）。
pub(crate) fn awake_secs() -> u64 {
    filesearch_winfs::awake_time().as_secs()
}

/// 单个正在运行的卷追平线程控制句柄。
///
/// 唯一所有权归属 `supervisor` 内部受管列表。
pub(crate) struct TailHandle {
    /// 协作式停止标志。
    stop: Arc<AtomicBool>,
    /// 与所属卷状态共享的条件变量原语，用于立即唤醒空闲退避等待中的追平线程。
    wake: Arc<(Mutex<()>, Condvar)>,
    /// OS 线程 JoinHandle（`None` 表示已 join）。
    join: Option<JoinHandle<()>>,
    /// 对应卷的挂载前缀，用于诊断日志定位。
    pub(crate) mount: String,
    /// 线程自报存活脉冲。
    pub(crate) pulse: Arc<TailPulse>,
    /// 复制自目标线程的真实内核句柄，用于卡死时跨线程取消同步 I/O。
    pub(crate) io_handle: Arc<filesearch_winfs::ThreadIoHandle>,
}

impl TailHandle {
    /// 置位停止标志、唤醒等待中的追平线程并阻塞 join（仅用于已退出或确认会迅速响应的线程）。
    pub(crate) fn shutdown(mut self) {
        self.signal_stop();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }

    /// 非阻塞地置位停止标志并通过条件变量立即唤醒追平线程准备退出。
    pub(crate) fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        let (lock, cv) = &*self.wake;
        let _guard = lock.lock();
        cv.notify_all();
    }

    /// 检查追平线程是否已结束运行。
    pub(crate) fn is_finished(&self) -> bool {
        self.join
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }
}

/// 为指定卷启动独立的 USN 追平 OS 线程；线程首先执行全量建库，再进入增量追平循环。
///
/// 参数：`state` 为卷共享状态；`handle` 为刚打开并已登记移除监听的卷设备句柄（所有权移入子线程）。
/// 返回：成功返回 [`TailHandle`]；线程创建或复制线程句柄失败返回 `io::Error`。
pub(crate) fn spawn(state: Arc<VolumeState>, handle: VolumeHandle) -> std::io::Result<TailHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let wake = Arc::clone(&state.wake);
    let pulse = Arc::new(TailPulse::new());
    let pulse_thread = pulse.clone();
    let mount = state.mount_prefix().to_string();
    let (io_tx, io_rx) = std::sync::mpsc::sync_channel(1);
    let join = std::thread::Builder::new()
        .name(format!("hare-fs-tail-{mount}"))
        .spawn(move || {
            let io = filesearch_winfs::current_thread_io_handle();
            let usable = io.is_ok();
            let _ = io_tx.send(io);
            if !usable {
                return;
            }
            let _retired = pulse_thread.retire_on_drop();
            tail_loop(&state, handle, &stop_thread, &pulse_thread);
        })?;
    let io_handle = io_rx
        .recv()
        .map_err(|_| std::io::Error::other("tail thread died before sending its handle"))?
        .map_err(|e| std::io::Error::other(format!("duplicating tail thread handle: {e}")))?;
    Ok(TailHandle {
        stop,
        wake,
        join: Some(join),
        mount,
        pulse,
        io_handle: Arc::new(io_handle),
    })
}

fn tail_loop(state: &VolumeState, handle: VolumeHandle, stop: &AtomicBool, pulse: &TailPulse) {
    let handle = &handle;
    let mut rescans: u32 = 0;

    let first = if state.indexed.load(Ordering::Acquire) {
        rescan(state, handle, pulse, RescanReason::NoCursor, stop)
    } else if matches!(state.status(), VolumeStatus::RecoveringSnapshot) {
        recover_from_snapshot(state, handle, pulse, stop)
    } else {
        first_build(state, handle, pulse, stop)
    };
    let Some(cursor) = first else {
        return;
    };

    let mut start_usn = cursor.next_usn;
    let mut journal_id = cursor.journal_id;
    let mut buf = vec![0u8; READ_BUFFER_BYTES];
    let mut failing_since: Option<Instant> = None;
    let mut backoff = RETRY_BACKOFF_MIN;
    let mut idle_poll = IDLE_POLL_MIN;
    let mut degraded = false;

    while !stop.load(Ordering::Acquire) {
        pulse.beat();

        if state.rescan_requested.swap(false, Ordering::AcqRel) {
            match rescan(state, handle, pulse, RescanReason::NoCursor, stop) {
                Some(c) => {
                    start_usn = c.next_usn;
                    journal_id = c.journal_id;
                    failing_since = None;
                    backoff = RETRY_BACKOFF_MIN;
                    idle_poll = IDLE_POLL_MIN;
                    degraded = false;
                }
                None => return,
            }
            continue;
        }

        match read_usn_journal(handle, start_usn, journal_id, REASON_MASK, 0, &mut buf) {
            Ok(bytes) => {
                if degraded {
                    tracing::info!(
                        volume = %state.mount_prefix(),
                        "journal reads recovered; volume is InSync again"
                    );
                    state.set_status(VolumeStatus::InSync);
                    degraded = false;
                }
                failing_since = None;
                backoff = RETRY_BACKOFF_MIN;

                let walk = match walk_journal_buffer(&buf[..bytes]) {
                    Ok(w) => w,
                    Err(e) => {
                        match bounded_rescan(
                            state,
                            handle,
                            pulse,
                            RescanReason::ParserAnomaly,
                            &format!("{e:?}"),
                            &mut rescans,
                            stop,
                        ) {
                            Some(c) => {
                                start_usn = c.next_usn;
                                journal_id = c.journal_id;
                                idle_poll = IDLE_POLL_MIN;
                                continue;
                            }
                            None => return,
                        }
                    }
                };

                if walk.records.is_empty() {
                    start_usn = walk.next_usn;
                    sleep_idle_interruptible(stop, &state.rescan_requested, &state.wake, idle_poll);
                    idle_poll = next_idle_poll(idle_poll);
                    continue;
                }

                idle_poll = IDLE_POLL_MIN;
                if !apply_journal_records(
                    state,
                    handle,
                    &walk.records,
                    journal_id,
                    walk.next_usn,
                    stop,
                    pulse,
                ) {
                    return;
                }
                start_usn = walk.next_usn;
                rescans = 0;
            }
            Err(e) if e.code == ERROR_JOURNAL_ENTRY_DELETED => {
                match bounded_rescan(
                    state,
                    handle,
                    pulse,
                    RescanReason::EntryDeletedError,
                    &e.to_string(),
                    &mut rescans,
                    stop,
                ) {
                    Some(c) => {
                        start_usn = c.next_usn;
                        journal_id = c.journal_id;
                        failing_since = None;
                        backoff = RETRY_BACKOFF_MIN;
                        idle_poll = IDLE_POLL_MIN;
                        degraded = false;
                    }
                    None => return,
                }
            }
            Err(e)
                if e.code == ERROR_JOURNAL_NOT_ACTIVE
                    || e.code == ERROR_JOURNAL_DELETE_IN_PROGRESS =>
            {
                let reason = if e.code == ERROR_JOURNAL_NOT_ACTIVE {
                    RescanReason::JournalNotActive
                } else {
                    RescanReason::JournalDeleteInProgress
                };
                match bounded_rescan(
                    state,
                    handle,
                    pulse,
                    reason,
                    &e.to_string(),
                    &mut rescans,
                    stop,
                ) {
                    Some(c) => {
                        start_usn = c.next_usn;
                        journal_id = c.journal_id;
                        failing_since = None;
                        backoff = RETRY_BACKOFF_MIN;
                        idle_poll = IDLE_POLL_MIN;
                        degraded = false;
                    }
                    None => return,
                }
            }
            Err(e) => {
                let since = *failing_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= ESCALATE_AFTER {
                    match bounded_rescan(
                        state,
                        handle,
                        pulse,
                        RescanReason::ReadsKeptFailing,
                        &e.to_string(),
                        &mut rescans,
                        stop,
                    ) {
                        Some(c) => {
                            start_usn = c.next_usn;
                            journal_id = c.journal_id;
                            failing_since = None;
                            backoff = RETRY_BACKOFF_MIN;
                            idle_poll = IDLE_POLL_MIN;
                            degraded = false;
                        }
                        None => return,
                    }
                    continue;
                }
                if !degraded && since.elapsed() >= DEGRADE_AFTER {
                    tracing::error!(
                        volume = %state.mount_prefix(),
                        error = %e,
                        failing_for_secs = since.elapsed().as_secs(),
                        "journal reads keep failing; marking volume Rescanning"
                    );
                    state.set_status(VolumeStatus::Rescanning);
                    degraded = true;
                } else {
                    tracing::warn!(volume = %state.mount_prefix(), error = %e, "journal read failed; retrying");
                }
                idle_poll = IDLE_POLL_MIN;
                sleep_unless_stopped(stop, &state.wake, backoff);
                backoff = (backoff * 2).min(RETRY_BACKOFF_MAX);
            }
        }
    }
}

/// 计算连续空读后下一次空闲轮询退避时长（按 2 倍步进并钳位至 `[IDLE_POLL_MIN, IDLE_POLL_MAX]`）。
///
/// 参数：`current` 为刚完成的本次空闲等待时长。
/// 返回：下一次连续空读应使用的等待时长（50 ms → 100 ms → 200 ms → 400 ms → 500 ms）。
fn next_idle_poll(current: Duration) -> Duration {
    current
        .saturating_mul(2)
        .clamp(IDLE_POLL_MIN, IDLE_POLL_MAX)
}

/// 基于共享条件变量阻塞等待 `total` 时长（消除 50 ms 分片轮询），
/// 期间若 `stop` 或外部 `rescan_requested` 置位并通知 `wake` 则立即返回。
///
/// 参数：`stop` 为线程停机标志；`rescan_requested` 为外部重扫请求标志；
/// `wake` 为停机/重扫共享条件变量原语；`total` 为本轮退避目标时长。
fn sleep_idle_interruptible(
    stop: &AtomicBool,
    rescan_requested: &AtomicBool,
    wake: &(Mutex<()>, Condvar),
    total: Duration,
) {
    let deadline = Instant::now() + total;
    let (lock, cv) = wake;
    let mut guard = lock.lock();
    while !stop.load(Ordering::Acquire) && !rescan_requested.load(Ordering::Acquire) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let _ = cv.wait_for(&mut guard, left);
    }
}

fn compact_index(state: &VolumeState) {
    let started = Instant::now();
    let guard = state.index.upgradable_read();
    let Some(plan) = guard.plan_compaction() else {
        return;
    };
    let planned = started.elapsed();

    let install_started = Instant::now();
    let mut index = parking_lot::RwLockUpgradableReadGuard::upgrade(guard);
    let before = index.generation();
    let old = index.apply_compaction(plan);
    let moved = (index.generation() != before).then(|| index.generation());
    drop(index);
    let blocked = install_started.elapsed();
    if let Some(generation) = moved {
        state.publish(generation);
    }
    if old.folder_fixes() > 0 {
        tracing::info!(
            volume = %state.mount_prefix(),
            folders = old.folder_fixes(),
            "compaction corrected folder totals"
        );
    }
    drop(old);
    tracing::debug!(
        volume = %state.mount_prefix(),
        planned_ms = planned.as_millis() as u64,
        blocked_ms = blocked.as_millis() as u64,
        "compacted name arenas"
    );
}

fn merge_names(state: &VolumeState) {
    let guard = state.index.upgradable_read();
    let Some(plan) = guard.plan_name_merge() else {
        return;
    };
    let mut index = parking_lot::RwLockUpgradableReadGuard::upgrade(guard);
    let old = index.install_name_merge(plan);
    drop(index);
    drop(old);
}

fn reserve_room(state: &VolumeState, room: Room) {
    let guard = state.index.upgradable_read();
    let Some(plan) = guard.plan_room(room) else {
        return;
    };
    let mut index = parking_lot::RwLockUpgradableReadGuard::upgrade(guard);
    let old = index.install_room(plan);
    drop(index);
    drop(old);
}

/// 为发生硬链接变更的 FRN 在锁外查询全集路径并写回内存索引对账。
///
/// 参数：`state` 为卷运行态；`handle` 为卷句柄；`frns` 为待对账 FRN 列表；
/// `stop` 为协作停机标志；`pulse` 为线程存活脉冲。
/// 返回：完整完成且未收到停机信号返回 `true`；被 `stop` 中断返回 `false`。
fn reconcile_links(
    state: &VolumeState,
    handle: &VolumeHandle,
    frns: &[Frn],
    stop: &AtomicBool,
    pulse: &TailPulse,
) -> bool {
    if frns.is_empty() {
        return !stop.load(Ordering::Acquire);
    }
    let mut dropped = 0u64;
    let walks = walk_each_once(frns, |frn| {
        if stop.load(Ordering::Acquire) {
            return ControlFlow::Break(());
        }
        pulse.beat();
        ControlFlow::Continue(match filesearch_winfs::link_paths(handle, frn.0) {
            Ok(Some(l)) if !l.is_empty() => Some(l),
            Ok(_) => None,
            Err(e) => {
                tracing::debug!(volume = %state.mount_prefix(), frn = frn.0, error = %e, "link walk failed");
                dropped += 1;
                None
            }
        })
    });
    let ControlFlow::Continue(walks) = walks else {
        return false;
    };
    let walked = in_batch_order(frns, &walks);
    if !walked.is_empty() || dropped > 0 {
        reserve_room(
            state,
            Room::for_links(
                walked
                    .iter()
                    .flat_map(|(_, links)| links.iter())
                    .map(|wide| 3 * wide.len()),
            ),
        );
        let mut index = state.write_index();
        dropped += apply_link_walks(&mut index, &walked);
        if !walked.is_empty() {
            index.note_changed();
        }
        if dropped > 0 {
            index.note_link_reconciles_dropped(dropped);
        }
    }
    !stop.load(Ordering::Acquire)
}

type LinkPaths = Vec<Vec<u16>>;

fn walk_each_once(
    frns: &[Frn],
    mut walk: impl FnMut(Frn) -> ControlFlow<(), Option<LinkPaths>>,
) -> ControlFlow<(), FxHashMap<Frn, Option<LinkPaths>>> {
    let mut walks = FxHashMap::default();
    for &frn in frns {
        if let Entry::Vacant(slot) = walks.entry(frn) {
            slot.insert(walk(frn)?);
        }
    }
    ControlFlow::Continue(walks)
}

fn in_batch_order<'a>(
    frns: &[Frn],
    walks: &'a FxHashMap<Frn, Option<LinkPaths>>,
) -> Vec<(Frn, &'a [Vec<u16>])> {
    frns.iter()
        .filter_map(|&frn| Some((frn, walks.get(&frn)?.as_deref()?)))
        .collect()
}

fn apply_link_walks(index: &mut VolumeIndex, walked: &[(Frn, &[Vec<u16>])]) -> u64 {
    let mut unreconciled = FxHashSet::default();
    'walks: for &(frn, links) in walked {
        let mut targets = Vec::with_capacity(links.len());
        for wide in links {
            let mut bytes = Vec::new();
            let lossy = filesearch_core::wtf8::from_utf16(wide, &mut bytes);
            let (dir, name) = split_parent(&bytes);
            let Some(parent) = resolve_scope(index, dir, false) else {
                unreconciled.insert(frn);
                continue 'walks;
            };
            targets.push(LinkTarget {
                parent,
                name: WtfName::new(name.to_vec(), lossy),
            });
        }
        if targets.is_empty() {
            unreconciled.insert(frn);
            continue;
        }
        index.reconcile_links(frn, &targets);
    }
    unreconciled.len() as u64
}

fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'\\' || b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

/// 为本批次变更的文件在锁外批量刷新大小与时间戳元数据。
///
/// 参数：`state` 为卷运行态；`handle` 为卷句柄；`frns` 为去重后的待刷新 FRN 列表；
/// `stop` 为协作停机标志；`pulse` 为线程存活脉冲。
/// 返回：完整完成且未收到停机信号返回 `true`；被 `stop` 中断返回 `false`。
fn enrich_stats(
    state: &VolumeState,
    handle: &VolumeHandle,
    frns: &[u64],
    stop: &AtomicBool,
    pulse: &TailPulse,
) -> bool {
    if frns.is_empty() {
        return !stop.load(Ordering::Acquire);
    }
    let mut stats: Vec<(Frn, StatInfo)> = Vec::with_capacity(frns.len());
    let mut interrupted = false;
    for &frn in frns {
        if stop.load(Ordering::Acquire) {
            interrupted = true;
            break;
        }
        pulse.beat();
        match stat_file(handle, frn) {
            Ok(Some(s)) => stats.push((
                Frn(frn),
                StatInfo {
                    size: s.size,
                    mtime: s.mtime_ft,
                    ctime: s.ctime_ft,
                    atime: s.atime_ft,
                    attributes: s.attributes,
                },
            )),
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(volume = %state.mount_prefix(), frn, error = %e, "live stat failed")
            }
        }
    }
    if !stats.is_empty() {
        let mut index = state.write_index();
        for (frn, stat) in stats {
            index.set_stat_info(frn, &stat);
        }
        index.note_changed();
    }
    !interrupted && !stop.load(Ordering::Acquire)
}

/// 将一批 USN 日志记录提交到卷内存索引（不推进游标），返回待锁外处理的元数据与硬链接副作用清单。
///
/// 游标推进严格延迟到 [`enrich_stats`] 与 [`reconcile_links`] 全部无中断完成后执行，
/// 确保停机打断补全流程时冷启仍会幂等重放本批次。
fn commit_journal_batch(
    state: &VolumeState,
    records: &[filesearch_core::usn::ParsedUsnRecord],
) -> filesearch_core::index::ApplyOutcome {
    reserve_room(state, Room::for_records(records));
    let outcome = {
        let mut index = state.write_index();
        index.apply_batch(records)
    };
    for anomaly in &outcome.anomalies {
        tracing::debug!(volume = %state.mount_prefix(), ?anomaly, "index anomaly");
    }
    outcome
}

/// 在本批次锁外元数据补全与硬链接对账完整结束后，推进卷内存索引的 USN 游标并累计脏增量计数。
///
/// 参数：`state` 为卷运行态；`journal_id` 为日志 ID；`next_usn` 为批次结束后的下一 USN 游标；`batch_len` 为本批记录数。
fn advance_journal_cursor(state: &VolumeState, journal_id: u64, next_usn: i64, batch_len: u64) {
    let mut index = state.write_index();
    index.set_cursor(Some(SyncCursor::NtfsUsn {
        volume_serial: volume_serial_of(state.volume_key),
        journal_id,
        next_usn,
    }));
    state.record_dirty_deltas(batch_len);
}

/// 执行「微批入库 → 锁外补全元数据 → 锁外硬链接对账 → 推进游标」的完整批次事务（可注入锁外回调以供测试）。
///
/// 若 `stop` 在元数据补全或硬链接对账期间置位，本函数保持旧游标不变并返回 `false`，
/// 保证下次冷启或重放时能够幂等重跑本批次。
///
/// 返回：完整完成并推进游标返回 `true`；被 `stop` 中断返回 `false`。
fn apply_journal_records_with<E, L>(
    state: &VolumeState,
    records: &[filesearch_core::usn::ParsedUsnRecord],
    journal_id: u64,
    next_usn: i64,
    stop: &AtomicBool,
    enrich: E,
    reconcile: L,
) -> bool
where
    E: FnOnce(&[u64]) -> bool,
    L: FnOnce(&[Frn]) -> bool,
{
    let outcome = commit_journal_batch(state, records);

    let mut dirty: Vec<u64> = outcome
        .needs_stat
        .iter()
        .chain(&outcome.needs_link_reconcile)
        .map(|f| f.0)
        .collect();
    dirty.sort_unstable();
    dirty.dedup();

    if !enrich(&dirty) {
        return false;
    }
    if !reconcile(&outcome.needs_link_reconcile) {
        return false;
    }
    if stop.load(Ordering::Acquire) {
        return false;
    }

    advance_journal_cursor(state, journal_id, next_usn, records.len() as u64);

    if outcome.wants_merge {
        merge_names(state);
    }
    if outcome.wants_compact {
        compact_index(state);
    }
    true
}

/// 将一批 USN 日志记录应用到卷内存索引，在锁外完整补全文件 stat 与硬链接全集后再推进游标与脏计数。
///
/// 返回：完整完成并推进游标返回 `true`；若在补全或对账期间被 `stop` 中断则返回 `false`（保留旧游标）。
fn apply_journal_records(
    state: &VolumeState,
    handle: &VolumeHandle,
    records: &[filesearch_core::usn::ParsedUsnRecord],
    journal_id: u64,
    next_usn: i64,
    stop: &AtomicBool,
    pulse: &TailPulse,
) -> bool {
    apply_journal_records_with(
        state,
        records,
        journal_id,
        next_usn,
        stop,
        |dirty| enrich_stats(state, handle, dirty, stop, pulse),
        |links| reconcile_links(state, handle, links, stop, pulse),
    )
}

/// 基于已加载的磁盘快照游标执行 USN 离线增量追平；追平失败或日志回卷时删除快照并回退全量重扫。
fn recover_from_snapshot(
    state: &VolumeState,
    handle: &VolumeHandle,
    pulse: &TailPulse,
    stop: &AtomicBool,
) -> Option<JournalInfo> {
    let saved_cursor = state.index.read().cursor();
    let Some(saved_cursor @ SyncCursor::NtfsUsn { journal_id, .. }) = saved_cursor else {
        tracing::warn!(
            volume = %state.mount_prefix(),
            "recovering snapshot missing NtfsUsn cursor; running full MFT rescan"
        );
        return rescan(state, handle, pulse, RescanReason::NoCursor, stop);
    };
    let snap_path = match bootstrap::safe_snapshot_path_for_read(state.volume_key) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                volume = %state.mount_prefix(),
                error = %e,
                "snapshot path validation failed during recovery; running full MFT rescan"
            );
            return rescan(state, handle, pulse, RescanReason::NoCursor, stop);
        }
    };

    tracing::info!(
        volume = %state.mount_prefix(),
        "catching up volume snapshot via USN journal"
    );
    let mut caught_up_deltas = 0u64;
    let outcome = bootstrap::catch_up_snapshot_with(
        &snap_path,
        volume_serial_of(state.volume_key),
        saved_cursor,
        stop,
        || {
            pulse.beat();
            bootstrap::ensure_journal(handle, &state.guid)
        },
        |start_usn, jid, buf| {
            pulse.beat();
            read_usn_journal(handle, start_usn, jid, REASON_MASK, 0, buf)
        },
        |records, next_usn| {
            pulse.beat();
            if apply_journal_records(state, handle, records, journal_id, next_usn, stop, pulse) {
                caught_up_deltas = caught_up_deltas.saturating_add(records.len() as u64);
            }
            Ok(())
        },
    );

    match outcome {
        bootstrap::RecoveryOutcome::CaughtUp(journal) => {
            let generation = {
                let mut index = state.index.write();
                index.set_cursor(Some(SyncCursor::NtfsUsn {
                    volume_serial: volume_serial_of(state.volume_key),
                    journal_id: journal.journal_id,
                    next_usn: journal.next_usn,
                }));
                index.set_status(VolumeStatus::InSync);
                *state.metadata_pending.write() = false;
                *state.journal_max_bytes.write() = Some(journal.maximum_size);
                state.snapshot_only.store(false, Ordering::Release);
                state.indexed.store(true, Ordering::Release);
                index.generation()
            };
            state.publish(generation);
            alloc::collect_allocator();
            tracing::info!(
                volume = %state.mount_prefix(),
                entries = state.index.read().entry_count(),
                caught_up_deltas,
                next_usn = journal.next_usn,
                "snapshot caught up via USN journal; volume is InSync"
            );
            Some(journal)
        }
        bootstrap::RecoveryOutcome::RescanRequired => {
            tracing::warn!(
                volume = %state.mount_prefix(),
                "USN snapshot catch-up unusable; discarded snapshot and running full MFT rescan"
            );
            rescan(state, handle, pulse, RescanReason::NoCursor, stop)
        }
        bootstrap::RecoveryOutcome::Stopped => None,
    }
}

fn bounded_rescan(
    state: &VolumeState,
    handle: &VolumeHandle,
    pulse: &TailPulse,
    reason: RescanReason,
    detail: &str,
    rescans: &mut u32,
    stop: &AtomicBool,
) -> Option<JournalInfo> {
    *rescans += 1;
    if *rescans > MAX_RESCANS {
        mark_failed(
            state,
            reason,
            &format!("{detail}: too many rescans, giving up"),
        );
        return None;
    }
    rescan(state, handle, pulse, reason, stop)
}

fn first_build(
    state: &VolumeState,
    handle: &VolumeHandle,
    pulse: &TailPulse,
    stop: &AtomicBool,
) -> Option<JournalInfo> {
    let journal = bootstrap::ensure_journal(handle, &state.guid);
    let built = {
        let _busy = pulse.busy_scope();
        state.set_status(VolumeStatus::Bootstrapping);
        tracing::info!(volume = %state.mount_prefix(), "indexing volume");
        match bootstrap::build_index(handle, state.mount_prefix(), Some(stop)) {
            Ok(Some(built)) => built,
            Ok(None) => return None,
            Err(e) => {
                mark_failed(
                    state,
                    RescanReason::NoCursor,
                    &format!("first build failed: {e:#}"),
                );
                return None;
            }
        }
    };
    let layout_secs = built.layout_secs;
    let enum_secs = built.enum_secs;
    let cursor = install(state, built, journal);
    alloc::collect_allocator();

    match journal {
        JournalSetup::Active(_) => tracing::info!(
            volume = %state.mount_prefix(),
            entries = state.index.read().entry_count(),
            layout_secs,
            ?enum_secs,
            "volume indexed; tailing journal"
        ),
        JournalSetup::Refused => tracing::info!(
            volume = %state.mount_prefix(),
            layout_secs,
            ?enum_secs,
            "no USN journal; volume is indexed as a static snapshot"
        ),
        JournalSetup::Unavailable => {
            tracing::warn!(
                volume = %state.mount_prefix(),
                layout_secs,
                ?enum_secs,
                "USN journal unavailable; waiting to rebuild once journal becomes readable"
            );
            return rescan(state, handle, pulse, RescanReason::NoCursor, stop);
        }
    }
    cursor
}

fn rescan(
    state: &VolumeState,
    handle: &VolumeHandle,
    pulse: &TailPulse,
    reason: RescanReason,
    stop: &AtomicBool,
) -> Option<JournalInfo> {
    let journal = wait_for_journal(
        state,
        || bootstrap::ensure_journal(handle, &state.guid),
        pulse,
        stop,
    )?;

    tracing::warn!(volume = %state.mount_prefix(), ?reason, "rebuilding volume index");
    let _busy = pulse.busy_scope();
    state.clear_snapshot_needed();
    state.set_status(VolumeStatus::Rescanning);

    let built = match bootstrap::build_index(handle, state.mount_prefix(), Some(stop)) {
        Ok(Some(built)) => built,
        Ok(None) => return None,
        Err(e) => {
            mark_failed(state, reason, &format!("rescan rebuild failed: {e:#}"));
            return None;
        }
    };

    let layout_secs = built.layout_secs;
    let enum_secs = built.enum_secs;
    let cursor = install(state, built, journal);
    alloc::collect_allocator();

    match journal {
        JournalSetup::Active(_) => tracing::info!(
            volume = %state.mount_prefix(),
            entries = state.index.read().entry_count(),
            layout_secs,
            ?enum_secs,
            "rescan complete; tailing resumed"
        ),
        JournalSetup::Refused => tracing::info!(
            volume = %state.mount_prefix(),
            layout_secs,
            ?enum_secs,
            "volume refused new USN journal; static snapshot mode"
        ),
        JournalSetup::Unavailable => tracing::warn!(
            volume = %state.mount_prefix(),
            layout_secs,
            ?enum_secs,
            "rescan rebuilt index but journal unavailable"
        ),
    }
    cursor
}

fn wait_for_journal(
    state: &VolumeState,
    mut ask: impl FnMut() -> JournalSetup,
    pulse: &TailPulse,
    stop: &AtomicBool,
) -> Option<JournalSetup> {
    let mut wait = RETRY_BACKOFF_MIN;
    let mut waited = false;
    loop {
        let journal = ask();
        if journal != JournalSetup::Unavailable {
            if waited {
                tracing::info!(volume = %state.mount_prefix(), "USN journal readable again");
            }
            return Some(journal);
        }
        if !waited {
            tracing::warn!(
                volume = %state.mount_prefix(),
                "USN journal unavailable; waiting before rebuilding index"
            );
            state.set_status(VolumeStatus::Rescanning);
            waited = true;
        }
        let mut left = wait;
        while !left.is_zero() {
            pulse.beat();
            let step = left.min(RETRY_BACKOFF_MAX);
            sleep_unless_stopped(stop, &state.wake, step);
            if stop.load(Ordering::Acquire) {
                return None;
            }
            left -= step;
        }
        wait = (wait * 2).min(JOURNAL_WAIT_MAX);
    }
}

fn install(
    state: &VolumeState,
    mut built: BuiltIndex,
    journal: JournalSetup,
) -> Option<JournalInfo> {
    built.index.set_status(journal.built_status());
    let sync_cursor = journal.cursor().map(|c| SyncCursor::NtfsUsn {
        volume_serial: volume_serial_of(state.volume_key),
        journal_id: c.journal_id,
        next_usn: c.next_usn,
    });
    built.index.set_cursor(sync_cursor);
    state
        .snapshot_only
        .store(matches!(journal, JournalSetup::Refused), Ordering::Release);

    let has_cursor = journal.cursor().is_some();
    let old_index;
    let generation = {
        let mut index = state.index.write();
        let before = index.generation();
        old_index = std::mem::replace(&mut *index, built.index);
        index.continue_generation(before);
        *state.metadata_pending.write() = built.metadata_pending;
        *state.journal_max_bytes.write() = journal.cursor().map(|c| c.maximum_size);
        state.indexed.store(true, Ordering::Release);
        state.reset_snapshot_track_on_install(has_cursor);
        index.generation()
    };
    // 在写锁释放后再析构旧索引，避免大卷重扫释放堆内存期间阻塞并发查询。
    drop(old_index);
    state.publish(generation);
    if has_cursor {
        crate::watch::wake_snapshot_worker();
    }
    journal.cursor()
}

/// 基于共享条件变量阻塞等待 `total` 时长（消除 50 ms 分片轮询），收到停机通知时立即返回。
///
/// 参数：`stop` 为线程停机标志；`wake` 为停机/重扫共享条件变量原语；`total` 为等待目标时长。
fn sleep_unless_stopped(stop: &AtomicBool, wake: &(Mutex<()>, Condvar), total: Duration) {
    let deadline = Instant::now() + total;
    let (lock, cv) = wake;
    let mut guard = lock.lock();
    while !stop.load(Ordering::Acquire) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let _ = cv.wait_for(&mut guard, left);
    }
}

fn mark_failed(state: &VolumeState, reason: RescanReason, detail: &str) {
    tracing::error!(
        volume = %state.mount_prefix(),
        ?reason,
        detail,
        "volume failed; its tail is stopping"
    );
    state.set_status(VolumeStatus::Failed(format!("{reason:?}: {detail}")));
}

/// 供 `supervisor` 读取静态时间常量（用于单元测试锁定超时契约）。
#[cfg(test)]
pub(crate) fn _pin_retry_backoff_max() -> Duration {
    RETRY_BACKOFF_MAX
}

#[cfg(test)]
mod tests {
    use super::*;
    use filesearch_core::index::{FrnMap, NTFS_ROOT_FRN};
    use filesearch_core::usn::ops_for;
    use filesearch_core::usn::record::ParsedUsnRecord;

    fn record_with(reason: u32) -> ParsedUsnRecord {
        ParsedUsnRecord {
            major_version: 2,
            frn: Frn(42),
            parent_frn: Frn(5),
            usn: 0,
            timestamp_ft: 0,
            reason,
            attributes: 0,
            name: b"f.txt".to_vec(),
            name_lossy: false,
        }
    }

    #[test]
    fn reason_mask_covers_every_bit_that_drives_an_index_op() {
        for pos in 0..32 {
            let bit = 1u32 << pos;
            let ops = ops_for(&record_with(bit));
            if !ops.is_empty() {
                assert_ne!(
                    REASON_MASK & bit,
                    0,
                    "reason bit {bit:#010x} yields {ops:?}, but REASON_MASK omits it"
                );
            }
        }
    }

    #[test]
    fn retry_policy_is_bounded_and_degrades() {
        assert!(DEGRADE_AFTER >= Duration::from_secs(1));
        assert!(DEGRADE_AFTER <= Duration::from_secs(30));
        assert!(RETRY_BACKOFF_MAX > RETRY_BACKOFF_MIN);
        assert!(RETRY_BACKOFF_MIN <= Duration::from_secs(1));
        assert!(ESCALATE_AFTER > DEGRADE_AFTER);
        assert!(ESCALATE_AFTER >= Duration::from_secs(20));
        assert!(ESCALATE_AFTER <= Duration::from_secs(120));
        assert!(JOURNAL_WAIT_MAX >= RETRY_BACKOFF_MAX);
        assert!(JOURNAL_WAIT_MAX <= Duration::from_secs(15 * 60));
    }

    #[test]
    fn pulse_transitions_busy_and_retire_on_unwind() {
        let p = Arc::new(TailPulse::new());
        assert!(matches!(p.load(), Pulse::Beat(_)));
        {
            let _busy = p.busy_scope();
            assert!(matches!(p.load(), Pulse::Busy(_)));
        }
        assert!(matches!(p.load(), Pulse::Beat(_)));

        let thread_p = p.clone();
        let joined = std::thread::spawn(move || {
            let _retired = thread_p.retire_on_drop();
            panic!("simulated panic");
        })
        .join();
        assert!(joined.is_err());
        assert_eq!(p.load(), Pulse::Retired);
    }

    #[test]
    fn install_publishes_status_cursor_and_snapshot_only_flag() {
        let state = VolumeState::found(
            r"\\?\Volume{0000000c-0000-0000-0000-000000000000}\".into(),
            vec![r"C:\".into()],
        );
        let mut idx = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        idx.set_mount_prefix(r"C:\");
        let built = BuiltIndex {
            index: idx,
            layout_secs: 0.1,
            enum_secs: None,
            metadata_pending: false,
        };
        let j = JournalInfo {
            journal_id: 7,
            first_usn: 0,
            next_usn: 4096,
            lowest_valid_usn: 0,
            max_usn: i64::MAX,
            maximum_size: 64 << 20,
        };
        let cursor = install(&state, built, JournalSetup::Active(j));
        assert_eq!(cursor, Some(j));
        assert_eq!(state.status(), VolumeStatus::InSync);
        assert!(!state.snapshot_only.load(Ordering::Acquire));
        assert!(state.indexed.load(Ordering::Acquire));
        assert!(state.should_shutdown_save());

        // Refused（无 USN 游标）不得置位待存基线快照标记
        let static_state = VolumeState::found(
            r"\\?\Volume{0000000d-0000-0000-0000-000000000000}\".into(),
            vec![r"D:\".into()],
        );
        let mut idx2 = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        idx2.set_mount_prefix(r"D:\");
        let built2 = BuiltIndex {
            index: idx2,
            layout_secs: 0.1,
            enum_secs: None,
            metadata_pending: false,
        };
        assert_eq!(install(&static_state, built2, JournalSetup::Refused), None);
        assert!(static_state.snapshot_only.load(Ordering::Acquire));
        assert!(!static_state.should_shutdown_save());
    }

    #[test]
    fn a_rescan_waits_for_an_unavailable_journal() {
        let state = VolumeState::found(
            r"\\?\Volume{0000000c-0000-0000-0000-000000000000}\".into(),
            vec![r"C:\".into()],
        );
        let j = JournalInfo {
            journal_id: 7,
            first_usn: 0,
            next_usn: 4096,
            lowest_valid_usn: 0,
            max_usn: i64::MAX,
            maximum_size: 64 << 20,
        };
        let mut answers = vec![JournalSetup::Unavailable, JournalSetup::Active(j)].into_iter();
        let got = wait_for_journal(
            &state,
            || answers.next().expect("one ask too many"),
            &TailPulse::new(),
            &AtomicBool::new(false),
        );
        assert_eq!(got, Some(JournalSetup::Active(j)));
    }

    #[test]
    fn walk_each_once_dedups_without_dropping_batch_order() {
        let frns = [Frn(1), Frn(2), Frn(1)];
        let mut seen = Vec::new();
        let walks = walk_each_once(&frns, |f| {
            seen.push(f);
            ControlFlow::Continue(Some(vec![vec![b'a' as u16]]))
        });
        let ControlFlow::Continue(walks) = walks else {
            panic!("unexpected break");
        };
        assert_eq!(seen, vec![Frn(1), Frn(2)]);
        assert_eq!(in_batch_order(&frns, &walks).len(), 3);
    }

    #[test]
    fn cursor_advances_only_after_enrich_and_reconcile_finish_without_stop() {
        let state = VolumeState::found(
            r"\\?\Volume{0000000c-0000-0000-0000-000000000000}\".into(),
            vec![r"C:\".into()],
        );
        let initial_cursor = SyncCursor::NtfsUsn {
            volume_serial: volume_serial_of(state.volume_key),
            journal_id: 99,
            next_usn: 4096,
        };
        state.index.write().set_cursor(Some(initial_cursor));

        let rec = ParsedUsnRecord {
            major_version: 2,
            frn: Frn(50),
            parent_frn: NTFS_ROOT_FRN,
            usn: 8000,
            timestamp_ft: 0,
            reason: USN_REASON_FILE_CREATE | USN_REASON_HARD_LINK_CHANGE | USN_REASON_CLOSE,
            attributes: 0x20,
            name: b"created.txt".to_vec(),
            name_lossy: false,
        };

        // 1. commit_journal_batch 自身不得提前推进游标。
        let _outcome = commit_journal_batch(&state, std::slice::from_ref(&rec));
        assert_eq!(state.index.read().cursor(), Some(initial_cursor));
        assert_eq!(state.dirty_deltas.load(Ordering::Acquire), 0);

        // 2. stop 在 enrich 阶段打断时，不得调用 reconcile 且保留旧游标。
        let stop_enrich = AtomicBool::new(false);
        let mut reconcile_called = false;
        let ok1 = apply_journal_records_with(
            &state,
            std::slice::from_ref(&rec),
            99,
            8192,
            &stop_enrich,
            |_| {
                assert_eq!(state.index.read().cursor(), Some(initial_cursor));
                stop_enrich.store(true, Ordering::Release);
                false
            },
            |_| {
                reconcile_called = true;
                true
            },
        );
        assert!(!ok1);
        assert!(!reconcile_called);
        assert_eq!(state.index.read().cursor(), Some(initial_cursor));
        assert_eq!(state.dirty_deltas.load(Ordering::Acquire), 0);

        // 3. stop 在 reconcile 阶段打断时，保留旧游标。
        let stop_reconcile = AtomicBool::new(false);
        let ok2 = apply_journal_records_with(
            &state,
            std::slice::from_ref(&rec),
            99,
            8192,
            &stop_reconcile,
            |_| {
                assert_eq!(state.index.read().cursor(), Some(initial_cursor));
                true
            },
            |_| {
                assert_eq!(state.index.read().cursor(), Some(initial_cursor));
                stop_reconcile.store(true, Ordering::Release);
                false
            },
        );
        assert!(!ok2);
        assert_eq!(state.index.read().cursor(), Some(initial_cursor));

        // 4. enrich 与 reconcile 均无中断完成且 !stop 后，游标与脏增量才正式推进。
        let stop_ok = AtomicBool::new(false);
        let mut saw_old_during_enrich = false;
        let mut saw_old_during_reconcile = false;
        let ok3 = apply_journal_records_with(
            &state,
            std::slice::from_ref(&rec),
            99,
            8192,
            &stop_ok,
            |dirty| {
                saw_old_during_enrich = state.index.read().cursor() == Some(initial_cursor);
                assert!(dirty.contains(&50));
                true
            },
            |links| {
                saw_old_during_reconcile = state.index.read().cursor() == Some(initial_cursor);
                assert!(links.contains(&Frn(50)));
                true
            },
        );
        assert!(ok3);
        assert!(saw_old_during_enrich);
        assert!(saw_old_during_reconcile);
        assert_eq!(state.dirty_deltas.load(Ordering::Acquire), 1);
        assert!(state.should_shutdown_save());
        assert_eq!(
            state.index.read().cursor(),
            Some(SyncCursor::NtfsUsn {
                volume_serial: volume_serial_of(state.volume_key),
                journal_id: 99,
                next_usn: 8192,
            })
        );
    }

    #[test]
    fn idle_poll_backs_off_boundedly_and_wakes_promptly_on_stop_or_rescan() {
        assert_eq!(IDLE_POLL_MIN, Duration::from_millis(50));
        assert_eq!(IDLE_POLL_MAX, Duration::from_millis(500));
        let mut poll = IDLE_POLL_MIN;
        let mut seq = vec![poll];
        for _ in 0..5 {
            poll = next_idle_poll(poll);
            seq.push(poll);
        }
        assert_eq!(
            seq,
            vec![
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(500),
                Duration::from_millis(500),
            ]
        );

        // 验证 500ms 退避睡眠可在 stop 置位后通过条件变量立即唤醒（< 20ms，无 50ms 切片延迟）。
        let stop = Arc::new(AtomicBool::new(false));
        let rescan = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let wake_bg = Arc::clone(&wake);
        let signaled_at = Arc::new(std::sync::Mutex::new(None));
        let signaled_bg = Arc::clone(&signaled_at);
        let waker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            *signaled_bg.lock().unwrap() = Some(Instant::now());
            stop_bg.store(true, Ordering::Release);
            let _guard = wake_bg.0.lock();
            wake_bg.1.notify_all();
        });
        sleep_idle_interruptible(&stop, &rescan, &wake, IDLE_POLL_MAX);
        let woke_at = Instant::now();
        waker.join().expect("join waker");
        let delay = woke_at.saturating_duration_since(signaled_at.lock().unwrap().unwrap());
        assert!(
            delay < Duration::from_millis(20),
            "sleep_idle_interruptible took {delay:?} after stop (expected < 20ms)"
        );

        // 验证 500ms 退避睡眠同样在 rescan_requested 置位后立即唤醒（< 20ms）。
        let stop2 = Arc::new(AtomicBool::new(false));
        let rescan2 = Arc::new(AtomicBool::new(false));
        let wake2 = Arc::new((Mutex::new(()), Condvar::new()));
        let rescan_bg = Arc::clone(&rescan2);
        let wake_bg2 = Arc::clone(&wake2);
        let signaled_at2 = Arc::new(std::sync::Mutex::new(None));
        let signaled_bg2 = Arc::clone(&signaled_at2);
        let waker2 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            *signaled_bg2.lock().unwrap() = Some(Instant::now());
            rescan_bg.store(true, Ordering::Release);
            let _guard = wake_bg2.0.lock();
            wake_bg2.1.notify_all();
        });
        sleep_idle_interruptible(&stop2, &rescan2, &wake2, IDLE_POLL_MAX);
        let woke_at2 = Instant::now();
        waker2.join().expect("join waker2");
        let delay2 = woke_at2.saturating_duration_since(signaled_at2.lock().unwrap().unwrap());
        assert!(
            delay2 < Duration::from_millis(20),
            "sleep_idle_interruptible took {delay2:?} after rescan_requested (expected < 20ms)"
        );
    }
}
