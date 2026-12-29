// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 线程安全的单卷运行时状态与全局卷注册表（`VolumeRegistry`）。
//!
//! 每个卷的 [`VolumeIndex`] 独占一把 `parking_lot::RwLock`：追平线程仅在极短微批写入时持写锁，
//! 管道查询线程仅按单卷粒度持读锁，互不阻塞跨卷查询与重建。
//! 卷的挂载前缀、[`VolumeStatus`] 与 [`filesearch_core::SyncCursor`] 均以 [`VolumeIndex`] 为单一权威存储。

use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(test)]
use filesearch_core::IndexStore;
use filesearch_core::index::{FrnMap, NTFS_ROOT_FRN};
use filesearch_core::{VolumeIndex, VolumeKey, VolumeStatus};
use parking_lot::{Condvar, Mutex, RwLock, RwLockWriteGuard};

#[cfg(test)]
use crate::watch::announce_change;

/// 周期性后台写盘的脏窗口最短等待时长（15 分钟）。
pub(crate) const SNAPSHOT_PERIODIC_AGE: Duration = Duration::from_secs(15 * 60);
/// 周期性后台写盘的最低脏增量条数（配合 15 分钟窗口触发）。
pub(crate) const SNAPSHOT_PERIODIC_DELTAS: u64 = 1_000;
/// 卷空闲后台写盘的最短静默时长（60 秒）。
pub(crate) const SNAPSHOT_IDLE_AGE: Duration = Duration::from_secs(60);
/// 卷空闲后台写盘的最低脏增量条数（配合 60 秒空闲窗口触发）。
pub(crate) const SNAPSHOT_IDLE_DELTAS: u64 = 5_000;

/// 单卷磁盘快照脏状态与定时/空闲节流追踪元数据。
#[derive(Debug, Default)]
pub(crate) struct SnapshotTrack {
    /// 首次全量建库或全量重扫完成后尚未完成基线快照写盘时为 `true`。
    pub initial_save_pending: bool,
    /// 自上次成功落盘以来首次累计脏变更的时刻（用于 15 分钟周期阈值）。
    pub first_dirty_at: Option<Instant>,
    /// 最近一次收到增量变更的时刻（用于 60 秒空闲阈值）。
    pub last_dirty_at: Option<Instant>,
    /// 最近一次成功写盘完成时的时刻。
    pub last_saved_at: Option<Instant>,
    /// 全量安装代数（每次重建或快照加载自增，防止并发后台写盘覆盖较新的重扫结果）。
    pub install_epoch: u64,
}

/// 单个受管卷在守护进程内的共享运行态。
///
/// 由 `supervisor`、`tail`、`bootstrap` 与 `server` 共同持有 `Arc<VolumeState>`。
pub(crate) struct VolumeState {
    /// 稳定 16 字节卷唯一标识（由卷 GUID 确定性派生，用于快照命名与 `StatusResp`）。
    pub volume_key: VolumeKey,
    /// Windows 卷 GUID 设备路径（如 `\\?\Volume{...}\`）。
    pub guid: String,
    /// 挂载盘符或路径前缀列表（如 `["C:\\"]`；无盘符卷为空）。
    pub mounts: Vec<String>,
    /// 受读写锁保护的核心内存索引（同时作为 `mount_prefix`、`status`、`cursor` 的单一权威）。
    pub index: RwLock<VolumeIndex>,
    /// 最近一次全量建库是否因 `FILE_LAYOUT` 中途停止而缺少部分大小/修改时间元数据。
    pub metadata_pending: RwLock<bool>,
    /// 当前卷 USN 日志配置的最大容量（字节）；无可用日志时为 `None`。
    pub journal_max_bytes: RwLock<Option<u64>>,
    /// 标记是否已完成至少一次索引构建（区分首次构建与丢同步重建）。
    pub indexed: AtomicBool,
    /// 标记该卷是否因拒绝创建 USN 日志而处于只读快照模式（退出后不再重启追平线程）。
    pub snapshot_only: AtomicBool,
    /// 记录由 `RescanReq` 发起的外部全量重扫请求标志，追平循环消费后清零。
    pub rescan_requested: AtomicBool,
    /// 追平线程空闲退避与停机/重扫通知共享的条件变量原语。
    pub wake: Arc<(Mutex<()>, Condvar)>,
    /// 自上次成功保存快照以来累计应用的增量更新条目数（供脏盘节流判断）。
    pub dirty_deltas: AtomicU64,
    /// 磁盘快照异步保存状态追踪（首轮基线待存标志、脏窗口时间与安装代数）。
    pub snapshot_track: Mutex<SnapshotTrack>,
    /// 串行化同一卷的快照落盘操作，避免后台保存线程与停机刷盘线程并发写入同一路径。
    pub snapshot_save_lock: Mutex<()>,
    /// 最近一次向外部观察者发布的索引变更代数。
    pub published_generation: AtomicU64,
}

impl VolumeState {
    /// 构造刚发现的待索引卷状态（初始状态为 [`VolumeStatus::Bootstrapping`]）。
    ///
    /// 参数：`guid` 为卷 GUID 路径；`mounts` 为已探测到的挂载前缀列表。
    pub(crate) fn found(guid: String, mounts: Vec<String>) -> Self {
        let volume_key = volume_key_from_guid(&guid);
        let mut index = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        let prefix = mounts.first().unwrap_or(&guid).as_str();
        index.set_mount_prefix(prefix);
        index.set_status(VolumeStatus::Bootstrapping);
        Self {
            volume_key,
            guid,
            mounts,
            index: RwLock::new(index),
            metadata_pending: RwLock::new(false),
            journal_max_bytes: RwLock::new(None),
            indexed: AtomicBool::new(false),
            snapshot_only: AtomicBool::new(false),
            rescan_requested: AtomicBool::new(false),
            wake: Arc::new((Mutex::new(()), Condvar::new())),
            dirty_deltas: AtomicU64::new(0),
            snapshot_track: Mutex::new(SnapshotTrack::default()),
            snapshot_save_lock: Mutex::new(()),
            published_generation: AtomicU64::new(0),
        }
    }

    /// 基于冷启已校验加载的磁盘快照构造卷状态（初始状态保持 [`VolumeStatus::RecoveringSnapshot`]）。
    ///
    /// 参数：`guid` 为卷 GUID 路径；`mounts` 为实测挂载点；`index` 为已设置好恢复状态的卷索引。
    pub(crate) fn from_recovered_snapshot(
        guid: String,
        mounts: Vec<String>,
        index: VolumeIndex,
    ) -> Self {
        let volume_key = volume_key_from_guid(&guid);
        let generation = index.generation();
        Self {
            volume_key,
            guid,
            mounts,
            index: RwLock::new(index),
            metadata_pending: RwLock::new(false),
            journal_max_bytes: RwLock::new(None),
            indexed: AtomicBool::new(false),
            snapshot_only: AtomicBool::new(false),
            rescan_requested: AtomicBool::new(false),
            wake: Arc::new((Mutex::new(()), Condvar::new())),
            dirty_deltas: AtomicU64::new(0),
            snapshot_track: Mutex::new(SnapshotTrack {
                initial_save_pending: false,
                first_dirty_at: None,
                last_dirty_at: None,
                last_saved_at: Some(Instant::now()),
                install_epoch: 1,
            }),
            snapshot_save_lock: Mutex::new(()),
            published_generation: AtomicU64::new(generation),
        }
    }

    /// 包装已有 [`VolumeIndex`] 构造只读/内存测试卷状态（供集成测试与快照恢复复用）。
    ///
    /// 参数：`volume_key` 为卷键；`index` 为已就绪卷索引。
    #[cfg(test)]
    pub(crate) fn from_index(volume_key: VolumeKey, index: VolumeIndex) -> Self {
        let mount = index.mount_prefix().to_string();
        let mounts = if mount.is_empty() {
            Vec::new()
        } else {
            vec![mount.clone()]
        };
        let generation = index.generation();
        let indexed = !matches!(index.status(), VolumeStatus::Bootstrapping);
        Self {
            volume_key,
            guid: mount,
            mounts,
            index: RwLock::new(index),
            metadata_pending: RwLock::new(false),
            journal_max_bytes: RwLock::new(None),
            indexed: AtomicBool::new(indexed),
            snapshot_only: AtomicBool::new(false),
            rescan_requested: AtomicBool::new(false),
            wake: Arc::new((Mutex::new(()), Condvar::new())),
            dirty_deltas: AtomicU64::new(0),
            snapshot_track: Mutex::new(SnapshotTrack::default()),
            snapshot_save_lock: Mutex::new(()),
            published_generation: AtomicU64::new(generation),
        }
    }

    /// 获取索引写锁守卫，并在守卫释放时自动发布代数推进与累积脏计数。
    pub(crate) fn write_index(&self) -> IndexWrite<'_> {
        let guard = self.index.write();
        let before = guard.generation();
        IndexWrite {
            state: self,
            guard,
            before,
        }
    }

    /// 读取当前卷同步生命周期状态（以 `VolumeIndex::status` 为单一权威）。
    pub(crate) fn status(&self) -> VolumeStatus {
        self.index.read().status().clone()
    }

    /// 显式更新卷同步生命周期状态（在非写索引期间同步给查询端可见）。
    pub(crate) fn set_status(&self, status: VolumeStatus) {
        let generation = {
            let mut idx = self.index.write();
            idx.set_status(status);
            idx.generation()
        };
        self.publish(generation);
    }

    /// 发布最新索引代数并唤醒观察者。
    pub(crate) fn publish(&self, generation: u64) {
        self.published_generation
            .store(generation, Ordering::Release);
        #[cfg(test)]
        announce_change();
    }

    /// 记录一次增量变更计数，并更新脏窗口起止时刻供后台快照节流判定。
    pub(crate) fn record_dirty_deltas(&self, count: u64) {
        self.record_dirty_deltas_at(count, Instant::now());
    }

    /// 在指定单调时刻 `now` 记录增量变更计数（抽取以支持时间阈值确定性单测）。
    pub(crate) fn record_dirty_deltas_at(&self, count: u64, now: Instant) {
        if count > 0 {
            self.dirty_deltas.fetch_add(count, Ordering::Relaxed);
            let mut track = self.snapshot_track.lock();
            if track.first_dirty_at.is_none() {
                track.first_dirty_at = Some(now);
            }
            track.last_dirty_at = Some(now);
        }
    }

    /// 在安装全新索引时重置快照追踪元数据（不主动唤醒工作线程，由调用方在释放写锁后唤醒）。
    ///
    /// 参数：`has_cursor` 为 `true` 时标记等待基线快照异步写盘；否则清除保存需求。
    pub(crate) fn reset_snapshot_track_on_install(&self, has_cursor: bool) {
        self.dirty_deltas.store(0, Ordering::Release);
        let mut track = self.snapshot_track.lock();
        track.initial_save_pending = has_cursor;
        track.first_dirty_at = None;
        track.last_dirty_at = None;
        track.install_epoch = track.install_epoch.wrapping_add(1);
    }

    /// 标记刚完成首次全量建库或全量重扫：清零脏增量计数并置位待存基线快照标记（单元测试便捷入口）。
    #[cfg(test)]
    pub(crate) fn mark_initial_snapshot_needed(&self) {
        self.reset_snapshot_track_on_install(true);
        crate::watch::wake_snapshot_worker();
    }

    /// 当卷因无可用日志暂不具备可恢复游标或开始重扫时清除待存基线快照标记。
    pub(crate) fn clear_snapshot_needed(&self) {
        self.reset_snapshot_track_on_install(false);
    }

    /// 返回当前全量安装代数，供后台异步写盘对比确认落盘期间未发生重扫替换。
    pub(crate) fn install_epoch(&self) -> u64 {
        self.snapshot_track.lock().install_epoch
    }

    /// 判断在时刻 `now` 是否满足后台异步保存快照的触发条件：
    /// 1) 刚完成首次全量建库/重扫等待基线保存；
    /// 2) 距首条脏变更 ≥ 15 分钟且累计脏增量 ≥ 1,000 条；
    /// 3) 距最近脏变更已空闲 ≥ 60 秒且累计脏增量 ≥ 5,000 条。
    pub(crate) fn should_background_save(&self, now: Instant) -> bool {
        let deltas = self.dirty_deltas.load(Ordering::Acquire);
        let track = self.snapshot_track.lock();
        if track.initial_save_pending {
            return true;
        }
        if deltas == 0 {
            return false;
        }
        let periodic_hit = deltas >= SNAPSHOT_PERIODIC_DELTAS
            && track
                .first_dirty_at
                .is_some_and(|t| now.saturating_duration_since(t) >= SNAPSHOT_PERIODIC_AGE);
        let idle_hit = deltas >= SNAPSHOT_IDLE_DELTAS
            && track
                .last_dirty_at
                .is_some_and(|t| now.saturating_duration_since(t) >= SNAPSHOT_IDLE_AGE);
        periodic_hit || idle_hit
    }

    /// 判断停机时该卷是否存在尚未落盘的基线或脏变更。
    pub(crate) fn should_shutdown_save(&self) -> bool {
        self.dirty_deltas.load(Ordering::Acquire) > 0
            || self.snapshot_track.lock().initial_save_pending
    }

    /// 在快照成功原子落盘后扣减已包含的增量计数并刷新追踪时间戳。
    pub(crate) fn mark_snapshot_saved(
        &self,
        captured_deltas: u64,
        captured_epoch: u64,
        now: Instant,
    ) {
        let mut track = self.snapshot_track.lock();
        if track.install_epoch != captured_epoch {
            return;
        }
        let prev = self
            .dirty_deltas
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(captured_deltas))
            })
            .unwrap_or(0);
        let remaining = prev.saturating_sub(captured_deltas);
        track.initial_save_pending = false;
        track.last_saved_at = Some(now);
        if remaining == 0 {
            track.first_dirty_at = None;
            track.last_dirty_at = None;
        } else {
            track.first_dirty_at = Some(now);
        }
    }

    /// 标记触发一次用户请求的异步全量重扫，并立即唤醒处于空闲退避等待中的追平线程。
    pub(crate) fn request_rescan(&self) {
        self.rescan_requested.store(true, Ordering::Release);
        let (lock, cv) = &*self.wake;
        let _guard = lock.lock();
        cv.notify_all();
    }

    /// 返回用于路径展示与日志输出的挂载前缀（首选盘符，回退 GUID）。
    pub(crate) fn mount_prefix(&self) -> &str {
        self.mounts.first().unwrap_or(&self.guid).as_str()
    }
}

/// 持有卷索引写锁并在 `Drop` 时检查是否需要发布代数变更的 RAII 守卫。
///
/// 仅由 [`VolumeState::write_index`] 返回。
pub(crate) struct IndexWrite<'a> {
    /// 所属卷状态引用。
    state: &'a VolumeState,
    /// 底层 `VolumeIndex` 排他写锁守卫。
    guard: RwLockWriteGuard<'a, VolumeIndex>,
    /// 加锁前索引代数值，用于对比是否发生了外部可见变更。
    before: u64,
}

impl Deref for IndexWrite<'_> {
    type Target = VolumeIndex;

    fn deref(&self) -> &VolumeIndex {
        &self.guard
    }
}

impl DerefMut for IndexWrite<'_> {
    fn deref_mut(&mut self) -> &mut VolumeIndex {
        &mut self.guard
    }
}

impl Drop for IndexWrite<'_> {
    fn drop(&mut self) {
        let now = self.guard.generation();
        if now != self.before {
            self.state.publish(now);
        }
    }
}

/// 某一时刻受管卷集合的不可变快照切片，保障单次跨卷查询过程中卷列表稳定一致。
pub(crate) type VolumeSet = Arc<Vec<Arc<VolumeState>>>;

/// 守护进程动态卷注册表。
///
/// 仅在添加/移除卷时短时持有外层写锁替换 `Arc<Vec<_>>`，查询热路径仅克隆 `Arc` 零阻塞读取。
#[derive(Default)]
pub(crate) struct VolumeRegistry(
    /// 受保护的当前卷列表快照指针。
    RwLock<VolumeSet>,
);

impl VolumeRegistry {
    /// 从内存 [`IndexStore`] 批量构建注册表（供集成测试构造预填充服务端）。
    #[cfg(test)]
    pub(crate) fn from_index_store(mut store: IndexStore) -> Self {
        let keys: Vec<VolumeKey> = store.volumes().map(|(k, _)| k).collect();
        let mut vols = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(idx) = store.remove_volume(&key) {
                vols.push(Arc::new(VolumeState::from_index(key, idx)));
            }
        }
        Self(RwLock::new(Arc::new(vols)))
    }

    /// 返回当前时刻全部已注册卷的快照集合。
    pub(crate) fn current(&self) -> VolumeSet {
        self.0.read().clone()
    }

    /// 向注册表追加一个新卷并在下次快照生效。
    pub(crate) fn add(&self, volume: Arc<VolumeState>) {
        {
            let mut set = self.0.write();
            let mut volumes = Vec::clone(&set);
            volumes.push(volume);
            *set = Arc::new(volumes);
        }
        #[cfg(test)]
        announce_change();
    }

    /// 从注册表移除指定 `guid` 的卷并在下次快照生效。
    pub(crate) fn remove(&self, guid: &str) {
        {
            let mut set = self.0.write();
            let volumes = set.iter().filter(|v| v.guid != guid).cloned().collect();
            *set = Arc::new(volumes);
        }
        #[cfg(test)]
        announce_change();
    }
}

/// 从 Windows 卷 GUID 路径（`\\?\Volume{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}\`）确定性派生 [`VolumeKey`]。
///
/// 若路径包含标准 32 位十六进制 UUID 则直接按字节解析，否则回退为大小写折叠后的 128 位 FNV-1a 摘要。
pub(crate) fn volume_key_from_guid(guid_path: &str) -> VolumeKey {
    if let Some(start) = guid_path.find('{')
        && let Some(end_rel) = guid_path[start + 1..].find('}')
    {
        let inner = &guid_path[start + 1..start + 1 + end_rel];
        let hex: String = inner.chars().filter(|&c| c != '-').collect();
        if hex.len() == 32
            && let Some(key) = VolumeKey::from_hex(&hex.to_ascii_lowercase())
        {
            return key;
        }
    }
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0xaf63_bd4c_8601_b7df;
    for &b in guid_path.as_bytes() {
        let lb = b.to_ascii_lowercase();
        h1 ^= u64::from(lb);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 ^= u64::from(lb).wrapping_add(0x9e);
        h2 = h2.wrapping_mul(0x0100_0000_01b3);
    }
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&h1.to_le_bytes());
    out[8..].copy_from_slice(&h2.to_le_bytes());
    VolumeKey::from_bytes(out)
}

/// 生成供 [`IndexStore`] 与跨卷状态使用的确定性 64 位卷序列号（派生自 `VolumeKey` 前 8 字节）。
pub(crate) fn volume_serial_of(key: VolumeKey) -> u64 {
    u64::from_le_bytes(key.0[..8].try_into().expect("8-byte prefix"))
}

// 单元测试模块

#[cfg(test)]
mod tests {
    use super::*;

    const C: &str = r"\\?\Volume{0000000c-0000-0000-0000-000000000000}\";
    const D: &str = r"\\?\Volume{0000000d-0000-0000-0000-000000000000}\";
    const E: &str = r"\\?\Volume{0000000e-0000-0000-0000-000000000000}\";

    fn guids(set: &VolumeSet) -> Vec<&str> {
        set.iter().map(|v| v.guid.as_str()).collect()
    }

    #[test]
    fn a_found_volume_is_bootstrapping_until_its_first_build() {
        let found = VolumeState::found(C.into(), vec![r"C:\".into()]);
        assert_eq!(found.status(), VolumeStatus::Bootstrapping);
        assert!(found.index.read().is_incomplete());
        assert!(!found.indexed.load(Ordering::Acquire));
        assert_eq!(found.mount_prefix(), r"C:\");
    }

    #[test]
    fn snapshots_keep_their_volumes_and_the_order_survives_changes() {
        let registry = VolumeRegistry::default();
        for guid in [C, D, E] {
            registry.add(Arc::new(VolumeState::found(guid.into(), Vec::new())));
        }
        let before = registry.current();

        registry.remove(D);
        assert_eq!(guids(&before), [C, D, E]);
        assert_eq!(guids(&registry.current()), [C, E]);

        registry.add(Arc::new(VolumeState::found(D.into(), Vec::new())));
        assert_eq!(guids(&registry.current()), [C, E, D]);
        registry.remove("not indexed");
        assert_eq!(guids(&registry.current()), [C, E, D]);
    }

    #[test]
    fn volume_key_from_guid_extracts_standard_uuid_bytes_and_hashes_custom_paths() {
        let k = volume_key_from_guid(r"\\?\Volume{01234567-89ab-cdef-fedc-ba9876543210}\");
        assert_eq!(k.to_hex(), "0123456789abcdeffedcba9876543210");
        assert_ne!(
            volume_key_from_guid("custom-a"),
            volume_key_from_guid("custom-b")
        );
        assert_eq!(
            volume_key_from_guid("Custom-A"),
            volume_key_from_guid("custom-a")
        );
    }

    #[test]
    fn snapshot_save_thresholds_cover_initial_periodic_idle_and_shutdown() {
        let state = VolumeState::found(C.into(), vec![r"C:\".into()]);
        let t0 = Instant::now();

        assert!(!state.should_background_save(t0));
        assert!(!state.should_shutdown_save());

        // 1. 首次安装触发基线立即保存
        state.mark_initial_snapshot_needed();
        assert!(state.should_background_save(t0));
        assert!(state.should_shutdown_save());

        let epoch1 = state.install_epoch();
        state.mark_snapshot_saved(0, epoch1, t0);
        assert!(!state.should_background_save(t0));
        assert!(!state.should_shutdown_save());

        // 2. 未达增量或时长阈值不触发后台定期保存，但停机需要保存
        state.record_dirty_deltas_at(SNAPSHOT_PERIODIC_DELTAS, t0);
        assert!(state.should_shutdown_save());
        assert!(!state.should_background_save(t0 + Duration::from_secs(10)));

        // 达到 15 分钟且 >= 1,000 条 -> 触发定期保存
        let t_periodic = t0 + SNAPSHOT_PERIODIC_AGE;
        assert!(state.should_background_save(t_periodic));

        // 若旧 epoch 快照延迟返回，不得清除新安装之后的跟踪状态
        state.mark_snapshot_saved(SNAPSHOT_PERIODIC_DELTAS, epoch1.wrapping_sub(1), t_periodic);
        assert!(state.should_background_save(t_periodic));

        // 合法 epoch 保存期间又新增了 20 条增量，扣减后保留剩余增量
        state.record_dirty_deltas_at(20, t_periodic);
        state.mark_snapshot_saved(SNAPSHOT_PERIODIC_DELTAS, epoch1, t_periodic);
        assert_eq!(state.dirty_deltas.load(Ordering::Acquire), 20);
        assert!(!state.should_background_save(t_periodic));
        assert!(state.should_shutdown_save());

        // 3. 累计 >= 5,000 条且空闲 60 秒 -> 触发空闲保存
        state.record_dirty_deltas_at(SNAPSHOT_IDLE_DELTAS, t_periodic);
        assert!(!state.should_background_save(t_periodic + Duration::from_secs(30)));
        assert!(state.should_background_save(t_periodic + SNAPSHOT_IDLE_AGE));
    }

    #[test]
    fn from_recovered_snapshot_publishes_recovering_without_pending_save() {
        let mut idx = VolumeIndex::new(NTFS_ROOT_FRN, FrnMap::sparse());
        idx.set_mount_prefix(r"C:\");
        idx.set_status(VolumeStatus::RecoveringSnapshot);
        let state = VolumeState::from_recovered_snapshot(C.into(), vec![r"C:\".into()], idx);
        assert_eq!(state.status(), VolumeStatus::RecoveringSnapshot);
        assert!(state.index.read().is_incomplete());
        assert!(!state.indexed.load(Ordering::Acquire));
        assert!(!state.should_background_save(Instant::now()));
        assert!(!state.should_shutdown_save());
    }
}
