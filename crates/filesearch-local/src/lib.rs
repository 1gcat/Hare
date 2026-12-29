//! 跨平台、无特权本地目录检索回退引擎（`crossbeam-deque` + `notify`）。
//!
//! 仅依赖 `filesearch-core` 与平台无关标准/社区库，不调用任何操作系统特定原生 API：
//! - 通过 [`LocalIndexEngine`] 管理多根目录索引、冷启 `ZLFS` 磁盘快照验证恢复、后台增量对账、
//!   `notify` 实时增量同步与受限时预算的原子快照落盘。

pub mod id_map;
pub mod walker;
pub mod watcher;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone, Timelike};
use filesearch_core::filetime::{filetime_to_unix_ms, unix_ms_to_filetime};
#[cfg(windows)]
use filesearch_core::index::Column;
use filesearch_core::proto::{QueryResp, SortMode, VolumeStatusSummary};
use filesearch_core::query::{DateOrder, LocalClock, UtcClock};
use filesearch_core::snapshot::{
    FAST_COMPRESSION_LEVEL, encode_snapshot, load_verified, write_encoded_atomic,
};
use filesearch_core::source::{BootstrapStream, SyncCursor, VolumeDelta, VolumeKey, VolumeStatus};
use filesearch_core::types::{Frn, NIL, SortSpec};
use filesearch_core::{EntryRecord, IndexStore, QueryExecError, QuerySpec, VolumeIndex};
use parking_lot::{Condvar, Mutex, RwLock};
use rustc_hash::FxHashSet;
use tracing::{debug, info, warn};

use crate::id_map::{ROOT_ENTRY_ID, VolumeTracker, fold_key_component};
use crate::walker::{ExcludeMatcher, LocalBootstrapStream, is_existing_dir};
use crate::watcher::{
    BatchApplyOutcome, EventTranslator, RawWatchHandle, RecvOutcome, WatchedRoot,
    recv_coalesced_events,
};

/// 单次本地查询最大执行时间预算（对齐守护进程 3 秒预算）。
const LOCAL_QUERY_BUDGET: Duration = Duration::from_secs(3);
/// 本地磁盘快照允许加载的最大文件体积上限（256 MiB）。
const MAX_LOCAL_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;
/// 后台自动刷新脏快照的静默间隔。
const BACKGROUND_FLUSH_IDLE: Duration = Duration::from_secs(30);
/// 对账清理与大批量监听增量应用时的单次写锁分块上限，避免长时间阻塞并发检索读锁。
pub(crate) const WRITE_BATCH_CHUNK: usize = 4096;
/// 协调线程空闲期检查名池/目录大小紧缩的周期。
const PERIODIC_COMPACT_INTERVAL: Duration = Duration::from_secs(60);
/// 夏令时前跳间隙探测的最大向前步进分钟数（3 小时）。
const DST_GAP_MAX_MINUTES: i64 = 180;

/// 基于 `chrono::Local` 的平台无关本地时钟，使 `dm:today` 等日期查询遵循系统本地时区。
struct SystemLocalClock;

/// 将本地壁钟 FILETIME 转换为 UTC FILETIME；若落入夏令时春跳空洞（`LocalResult::None`），
/// 按 1 分钟步长向前探测至多 3 小时以定位跳变后首个有效本地边界时刻。
///
/// 入参：`tz` 为目标时区实现，`local` 为本地 wall-clock 对应的 FILETIME（100 ns 刻）。
/// 返回：对应的 UTC FILETIME；仅在极端越界或持续 3 小时仍无有效映射时返回 `None`。
fn resolve_local_to_utc<Tz: TimeZone>(tz: &Tz, local: i64) -> Option<i64> {
    let ms = filetime_to_unix_ms(local);
    let naive = DateTime::from_timestamp_millis(ms)?.naive_utc();
    if let Some(dt_local) = tz.from_local_datetime(&naive).earliest() {
        let sub_ms_ticks = local.rem_euclid(10_000);
        return Some(unix_ms_to_filetime(dt_local.timestamp_millis()).saturating_add(sub_ms_ticks));
    }
    // 夏令时前跳空洞：归整到整分钟后以 1 分钟步进向前搜索（最多 3 小时）找到跳变边界瞬间。
    let base_minute = naive
        - chrono::Duration::seconds(i64::from(naive.second()))
        - chrono::Duration::nanoseconds(i64::from(naive.nanosecond()));
    for step_mins in 1..=DST_GAP_MAX_MINUTES {
        let probe = base_minute + chrono::Duration::minutes(step_mins);
        if let Some(dt_local) = tz.from_local_datetime(&probe).earliest() {
            return Some(unix_ms_to_filetime(dt_local.timestamp_millis()));
        }
    }
    None
}

impl LocalClock for SystemLocalClock {
    fn now(&self) -> i64 {
        UtcClock.now()
    }

    fn to_local(&self, utc: i64) -> Option<i64> {
        let ms = filetime_to_unix_ms(utc);
        let dt_utc = DateTime::from_timestamp_millis(ms)?;
        let offset_secs = i64::from(dt_utc.with_timezone(&Local).offset().local_minus_utc());
        Some(utc.saturating_add(offset_secs.saturating_mul(10_000_000)))
    }

    fn to_utc(&self, local: i64) -> Option<i64> {
        resolve_local_to_utc(&Local, local)
    }

    fn week_start(&self) -> u8 {
        0
    }

    fn date_order(&self) -> DateOrder {
        DateOrder::YearMonthDay
    }
}

/// 单个配置根目录经规范化后的信息（含展示前缀、归一化对比键与稳定卷键）。
#[derive(Clone, Debug)]
struct NormalizedRoot {
    /// 用于文件遍历和监听的路径（已规范分隔符并保留用户输入大小写）。
    root_path: PathBuf,
    /// `fs::canonicalize` 后的物理路径（用于辅助剥离 OS 事件前缀）。
    canonical_root: Option<PathBuf>,
    /// 供 `VolumeIndex` 拼接命中路径的挂载前缀（以路径分隔符结尾）。
    mount_prefix: String,
    /// 由规范化根键确定的稳定 16 字节 [`VolumeKey`]。
    volume_key: VolumeKey,
}

/// 无损剥离 Windows verbatim 路径前缀（`\\?\C:\...` 与 `\\?\UNC\server\share\...`）。
///
/// 仅在 Windows 下逐组件重建 `PathBuf`，全程不调用 `to_string_lossy()` 以无损保留孤立
/// UTF-16 代理项；`\\?\Volume{GUID}\` 等特殊设备前缀及非 Windows 平台均原样返回。
///
/// 参数：`path` - 待规范化的原始路径。
/// 返回：剥离盘符或 UNC verbatim 前缀后的路径。
pub(crate) fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::path::{Component, Prefix};

        let mut components = path.components();
        let Some(Component::Prefix(prefix_comp)) = components.next() else {
            return path.to_path_buf();
        };

        let mut out = OsString::new();
        match prefix_comp.kind() {
            Prefix::VerbatimDisk(drive) => {
                out.push(format!("{}:\\", drive as char));
                let mut result = PathBuf::from(out);
                for comp in components {
                    if !matches!(comp, Component::RootDir) {
                        result.push(comp.as_os_str());
                    }
                }
                result
            }
            Prefix::VerbatimUNC(server, share) => {
                out.push("\\\\");
                out.push(server);
                out.push("\\");
                out.push(share);
                let mut result = PathBuf::from(out);
                for comp in components {
                    if !matches!(comp, Component::RootDir) {
                        result.push(comp.as_os_str());
                    }
                }
                result
            }
            Prefix::Verbatim(_) | Prefix::DeviceNS(_) | Prefix::UNC(_, _) | Prefix::Disk(_) => {
                path.to_path_buf()
            }
        }
    }
}

/// 将用户配置的根目录路径规范化为 `(清理后路径, 规范对比键, 带尾部分隔符的挂载前缀)`。
fn normalize_root_path(raw: &Path) -> Option<(PathBuf, Box<[u8]>, String)> {
    let stripped_raw = strip_verbatim_prefix(raw);
    let text = stripped_raw.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    #[cfg(windows)]
    let normalized_sep = trimmed.replace('/', "\\");
    #[cfg(not(windows))]
    let normalized_sep = trimmed.to_string();

    // 保留盘符根（如 `C:\`）与 POSIX 根（`/`），其余路径剥离多余尾部分隔符以便一致去重。
    let cleaned = if normalized_sep == "/" {
        "/".to_string()
    } else if normalized_sep.len() == 3
        && normalized_sep.as_bytes()[1] == b':'
        && normalized_sep.ends_with('\\')
    {
        normalized_sep
    } else {
        let stripped = normalized_sep.trim_end_matches(['\\', '/']);
        if stripped.len() == 2 && stripped.as_bytes().get(1) == Some(&b':') {
            format!("{stripped}\\")
        } else {
            stripped.to_string()
        }
    };

    if cleaned.is_empty() {
        return None;
    }

    let mount_prefix = if cleaned.ends_with(['\\', '/']) {
        cleaned.clone()
    } else if cleaned.starts_with('/') {
        format!("{cleaned}/")
    } else {
        format!("{cleaned}{}", std::path::MAIN_SEPARATOR)
    };

    let key = fold_key_component(cleaned.as_bytes());
    Some((PathBuf::from(&cleaned), key, mount_prefix))
}

/// 规范化所有配置根目录（去重）并计算联合配置指纹 `roots_hash`。
fn normalize_roots_and_hash(
    roots: &[PathBuf],
    excludes: &ExcludeMatcher,
) -> (Vec<NormalizedRoot>, [u8; 32]) {
    let mut seen_keys = FxHashSet::default();
    let mut normalized = Vec::new();
    let mut root_keys: Vec<Vec<u8>> = Vec::new();

    for raw in roots {
        let Some((root_path, key, mount_prefix)) = normalize_root_path(raw) else {
            continue;
        };
        if !seen_keys.insert(key.clone()) {
            continue;
        }
        let mut key_hasher = blake3::Hasher::new();
        key_hasher.update(b"hare.filesearch-local.volume.v1\0");
        key_hasher.update(&key);
        let digest = key_hasher.finalize();
        let mut vol_bytes = [0u8; 16];
        vol_bytes.copy_from_slice(&digest.as_bytes()[..16]);

        let canonical_root = fs::canonicalize(&root_path)
            .ok()
            .map(|p| strip_verbatim_prefix(&p));
        normalized.push(NormalizedRoot {
            root_path,
            canonical_root,
            mount_prefix,
            volume_key: VolumeKey::from_bytes(vol_bytes),
        });
        root_keys.push(key.to_vec());
    }

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"hare.filesearch-local.roots.v1\0");
    hasher.update(&(root_keys.len() as u64).to_le_bytes());
    for rk in &root_keys {
        hasher.update(&(rk.len() as u64).to_le_bytes());
        hasher.update(rk);
        hasher.update(b"\0");
    }
    let excl_keys = excludes.sorted_keys();
    hasher.update(&(excl_keys.len() as u64).to_le_bytes());
    for ek in &excl_keys {
        hasher.update(&(ek.len() as u64).to_le_bytes());
        hasher.update(ek);
        hasher.update(b"\0");
    }

    (normalized, *hasher.finalize().as_bytes())
}

/// 本地目录回退索引引擎运行状态快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalStatus {
    /// 已监控并纳入索引的有效根目录数量。
    pub watched_dirs: usize,
    /// 所有有效根目录当前已索引的实时条目总数。
    pub total_entries: u64,
    /// 是否正在执行初次扫描、快照恢复对账或同步断链重扫。
    pub incomplete: bool,
    /// 各受管根目录对应卷的摘要状态列表。
    pub volumes: Vec<VolumeStatusSummary>,
    /// 本次运行是否从已校验磁盘快照恢复。
    pub loaded_from_snapshot: bool,
}

/// 协调线程统一事件与控制消息载荷（合并 `notify` 监听事件与控制指令，消除空闲轮询）。
pub(crate) enum CoordinatorMsg {
    /// 来自 `notify` 的原始文件系统事件或错误。
    Watch(notify::Result<notify::Event>),
    /// 请求对全部有效根目录执行一次对账重扫。
    Rescan,
    /// 请求立即停止并退出后台循环。
    Shutdown,
}

/// 清空积压 `Watch` 事件时的控制消息保留结果。
enum DrainOutcome {
    /// 未遇到控制命令，继续常规循环。
    Continue,
    /// 清空期间遇到挂起的 `Rescan` 请求，须再次执行对账。
    Rescan,
    /// 清空期间遇到 `Shutdown` 指令，须立即退出协调线程。
    Shutdown,
}

/// 清空通道中积压的过期 `Watch` 事件，同时保留并上报 `Rescan` / `Shutdown` 控制指令。
///
/// 参数：`rx` 为协调线程统一消息接收端。
/// 返回：清空过程中观察到的最高优先级控制指令（[`DrainOutcome`]）。
fn drain_stale_watch_events(rx: &mpsc::Receiver<CoordinatorMsg>) -> DrainOutcome {
    let mut saw_rescan = false;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            CoordinatorMsg::Watch(_) => {}
            CoordinatorMsg::Rescan => saw_rescan = true,
            CoordinatorMsg::Shutdown => return DrainOutcome::Shutdown,
        }
    }
    if saw_rescan {
        DrainOutcome::Rescan
    } else {
        DrainOutcome::Continue
    }
}

/// 内部单个活动卷运行时上下文。
struct ActiveVolume {
    /// 规范化根目录信息。
    spec: NormalizedRoot,
    /// 该卷的轻量级合成 ID 分配器与未扫描目录追踪器（替代常驻双重路径树）。
    tracker: Arc<Mutex<VolumeTracker>>,
    /// 该卷对应的磁盘快照持久化路径（空表示禁用持久化）。
    snapshot_path: PathBuf,
}

/// 依据卷在多根列表中的位置与 `VolumeKey` 推导确定性磁盘快照路径。
fn volume_snapshot_path(
    base: &Path,
    total_volumes: usize,
    index: usize,
    key: VolumeKey,
) -> PathBuf {
    if base.as_os_str().is_empty() {
        return PathBuf::new();
    }
    if total_volumes <= 1 || index == 0 {
        return base.to_path_buf();
    }
    let hex = key.to_hex();
    let file_name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "local.zlfs.zst".to_string());
    let side_name = match file_name.strip_suffix(".zlfs.zst") {
        Some(stem) => format!("{stem}.{hex}.zlfs.zst"),
        None => format!("{file_name}.{hex}.zlfs.zst"),
    };
    base.with_file_name(side_name)
}

/// 将外部传入的 `snapshot_path` 规范化为实际文件路径（若传入目录则补全 `local.zlfs.zst`）。
fn resolve_snapshot_base_path(snapshot_path: PathBuf) -> PathBuf {
    if snapshot_path.as_os_str().is_empty() {
        return snapshot_path;
    }
    let text = snapshot_path.to_string_lossy();
    if snapshot_path.is_dir() || text.ends_with(['\\', '/']) {
        snapshot_path.join("local.zlfs.zst")
    } else {
        snapshot_path
    }
}

/// 尝试为全部活动根目录加载并严格校验磁盘快照（任一缺失或指纹不匹配均返回 `None` 触发冷建库）。
fn try_load_all_snapshots(
    specs: &[NormalizedRoot],
    base_snapshot_path: &Path,
    expected_roots_hash: [u8; 32],
) -> Option<Vec<(VolumeIndex, VolumeTracker)>> {
    if specs.is_empty() || base_snapshot_path.as_os_str().is_empty() {
        return None;
    }

    let mut loaded = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.iter().enumerate() {
        let path = volume_snapshot_path(base_snapshot_path, specs.len(), idx, spec.volume_key);
        let (cursor, mut vol_index) = match load_verified(&path, MAX_LOCAL_SNAPSHOT_BYTES) {
            Ok(pair) => pair,
            Err(err) => {
                debug!(path = %path.display(), error = %err, "local snapshot unavailable; running fresh scan");
                return None;
            }
        };

        let hash_matches = matches!(
            cursor,
            SyncCursor::LocalWatch { roots_hash, .. } if roots_hash == expected_roots_hash
        );
        if !hash_matches {
            debug!(path = %path.display(), "local snapshot roots_hash mismatch; invalidating stale snapshot");
            return None;
        }

        if fold_key_component(vol_index.mount_prefix().as_bytes())
            != fold_key_component(spec.mount_prefix.as_bytes())
        {
            debug!(
                path = %path.display(),
                snap_prefix = %vol_index.mount_prefix(),
                expected_prefix = %spec.mount_prefix,
                "local snapshot mount_prefix mismatch"
            );
            return None;
        }

        vol_index.set_mount_prefix(&spec.mount_prefix);
        #[cfg(windows)]
        vol_index.set_column(Column::Attributes, true);
        vol_index.set_status(VolumeStatus::RecoveringSnapshot);
        let tracker = VolumeTracker::from_volume_index(&vol_index);
        loaded.push((vol_index, tracker));
    }

    Some(loaded)
}

/// 判断自上次成功刷盘后是否存在未落盘的索引变更。
#[inline]
fn is_snapshot_dirty(mutation_gen: &AtomicU64, flushed_gen: &AtomicU64) -> bool {
    flushed_gen.load(Ordering::Acquire) < mutation_gen.load(Ordering::Acquire)
}

/// 推进索引单调变更代数（在持有 `store.write()` 期间调用，保证读锁快照捕获严格序）。
#[inline]
pub(crate) fn bump_mutation_gen(mutation_gen: &AtomicU64) {
    mutation_gen.fetch_add(1, Ordering::Release);
}

/// 基于 `crossbeam-deque` LIFO 并行遍历与 `notify` 实时监听的无特权本地目录索引引擎。
pub struct LocalIndexEngine {
    /// 多卷共享索引容器（查询持短读锁，增量/批写入持短写锁）。
    store: Arc<RwLock<IndexStore>>,
    /// 各有效根目录对应的快照落盘路径与卷键清单（用于 `flush_snapshot`）。
    volume_snapshots: Vec<(VolumeKey, PathBuf)>,
    /// 串行化磁盘快照写入的互斥锁（`flush_snapshot` 与后台 `flush_idle_snapshots` 共享）。
    snapshot_write_lock: Arc<Mutex<()>>,
    /// 协调器协作停止标记。
    stop: Arc<AtomicBool>,
    /// 是否处于初始建库或恢复重扫中（结果可能不完整）。
    incomplete: Arc<AtomicBool>,
    /// 单调递增的索引变更代数（每次索引变更均递增）。
    mutation_gen: Arc<AtomicU64>,
    /// 已成功原子落盘的最大变更代数（`flushed_gen < mutation_gen` 表示存在脏变）。
    flushed_gen: Arc<AtomicU64>,
    /// 初次扫描就绪通知原语（仅供 [`Self::wait_ready`] 阻塞等待）。
    ready_state: Arc<(Mutex<bool>, Condvar)>,
    /// 指示本次启动是否命中并加载了磁盘快照。
    loaded_from_snapshot: bool,
    /// 向协调线程投递监听事件及重扫/停止命令的统一通道。
    cmd_tx: mpsc::Sender<CoordinatorMsg>,
    /// 后台协调线程句柄（在 [`Drop`] 时安全收回）。
    worker_handle: Option<JoinHandle<()>>,
}

impl LocalIndexEngine {
    /// 启动本地目录索引引擎：优先校验并复用 `snapshot_path` 中的冷启快照，随后开启 `notify` 实时监听与后台扫描/对账。
    ///
    /// - `roots`：待索引根目录列表（自动跳过不存在的路径并去重）；
    /// - `excludes`：跳过遍历和监听的目录名列表；
    /// - `snapshot_path`：磁盘快照文件路径（空路径禁用持久化）。
    pub fn start(roots: Vec<PathBuf>, excludes: Vec<String>, snapshot_path: PathBuf) -> Self {
        let exclude_matcher = ExcludeMatcher::new(&excludes);
        let (all_normalized, roots_hash) = normalize_roots_and_hash(&roots, &exclude_matcher);
        let active_specs: Vec<NormalizedRoot> = all_normalized
            .into_iter()
            .filter(|r| is_existing_dir(&r.root_path))
            .collect();

        let base_snapshot_path = resolve_snapshot_base_path(snapshot_path);
        let mut store = IndexStore::new();
        let mut active_volumes = Vec::with_capacity(active_specs.len());
        let mut volume_snapshots = Vec::with_capacity(active_specs.len());
        let mut loaded_from_snapshot = false;

        if let Some(loaded_pairs) =
            try_load_all_snapshots(&active_specs, &base_snapshot_path, roots_hash)
        {
            loaded_from_snapshot = true;
            for (idx, (spec, (vol_index, tracker))) in
                active_specs.iter().zip(loaded_pairs).enumerate()
            {
                let snap_path = volume_snapshot_path(
                    &base_snapshot_path,
                    active_specs.len(),
                    idx,
                    spec.volume_key,
                );
                store.insert_volume(spec.volume_key, vol_index);
                volume_snapshots.push((spec.volume_key, snap_path));
                active_volumes.push(ActiveVolume {
                    spec: spec.clone(),
                    tracker: Arc::new(Mutex::new(tracker)),
                    snapshot_path: volume_snapshots.last().expect("just pushed").1.clone(),
                });
            }
        } else {
            for (idx, spec) in active_specs.iter().enumerate() {
                let snap_path = volume_snapshot_path(
                    &base_snapshot_path,
                    active_specs.len(),
                    idx,
                    spec.volume_key,
                );
                let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
                vol.set_mount_prefix(&spec.mount_prefix);
                vol.set_folder_sizes(true);
                #[cfg(windows)]
                vol.set_column(Column::Attributes, true);
                vol.set_status(VolumeStatus::Bootstrapping);
                store.insert_volume(spec.volume_key, vol);
                volume_snapshots.push((spec.volume_key, snap_path.clone()));
                active_volumes.push(ActiveVolume {
                    spec: spec.clone(),
                    tracker: Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID))),
                    snapshot_path: snap_path,
                });
            }
        }

        let store = Arc::new(RwLock::new(store));
        let snapshot_write_lock = Arc::new(Mutex::new(()));
        let stop = Arc::new(AtomicBool::new(false));
        let initially_empty = active_volumes.is_empty();
        let incomplete = Arc::new(AtomicBool::new(!initially_empty));
        let mutation_gen = Arc::new(AtomicU64::new(0));
        let flushed_gen = Arc::new(AtomicU64::new(0));
        let ready_state = Arc::new((Mutex::new(initially_empty), Condvar::new()));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        // 在后台遍历开始之前先注册 OS 目录监听，确保扫描窗口内发生的变更不会漏捕。
        let watch_paths: Vec<PathBuf> = active_volumes
            .iter()
            .map(|v| v.spec.root_path.clone())
            .collect();
        let watch_tx = cmd_tx.clone();
        let raw_watch = if watch_paths.is_empty() {
            None
        } else {
            match RawWatchHandle::start(&watch_paths, move |ev| {
                let _ = watch_tx.send(CoordinatorMsg::Watch(ev));
            }) {
                Ok(handle) => Some(handle),
                Err(err) => {
                    warn!(error = %err, "failed to initialize notify watcher; continuing with static scan");
                    None
                }
            }
        };

        let shared = CoordinatorShared {
            store: Arc::clone(&store),
            snapshot_write_lock: Arc::clone(&snapshot_write_lock),
            stop: Arc::clone(&stop),
            incomplete: Arc::clone(&incomplete),
            mutation_gen: Arc::clone(&mutation_gen),
            flushed_gen: Arc::clone(&flushed_gen),
            ready_state: Arc::clone(&ready_state),
        };
        let worker_handle = thread::Builder::new()
            .name("filesearch-local-coord".to_string())
            .spawn(move || {
                coordinator_loop(
                    active_volumes,
                    exclude_matcher,
                    roots_hash,
                    loaded_from_snapshot,
                    raw_watch,
                    cmd_rx,
                    shared,
                );
            })
            .ok();

        Self {
            store,
            volume_snapshots,
            snapshot_write_lock,
            stop,
            incomplete,
            mutation_gen,
            flushed_gen,
            ready_state,
            loaded_from_snapshot,
            cmd_tx,
            worker_handle,
        }
    }

    /// 执行 Everything 语法检索，区分语法非法/取消错误以供上层精细反馈。
    ///
    /// # 错误
    /// 当 `raw_query` 语法解析失败返回 [`QueryExecError::Parse`]，被取消返回 [`QueryExecError::Cancelled`]。
    pub fn try_query(
        &self,
        raw_query: &str,
        limit: u32,
        sort_mode: SortMode,
        enable_pinyin: bool,
        cancel: &AtomicBool,
    ) -> Result<QueryResp, QueryExecError> {
        let spec = QuerySpec {
            raw_query: raw_query.to_string(),
            offset: 0,
            limit: Some(limit),
            sort_mode,
            fallback_sort: SortSpec::default(),
            match_case: false,
            enable_pinyin,
        };
        let output = self.store.read().try_query_with_clock(
            &spec,
            &SystemLocalClock,
            cancel,
            LOCAL_QUERY_BUDGET,
        )?;
        let incomplete = output.incomplete || self.incomplete.load(Ordering::Acquire);
        Ok(QueryResp {
            query_id: 0,
            hits: output.hits,
            total_matched: output.total_matched,
            incomplete,
            elapsed_us: output.elapsed_us,
        })
    }

    /// 使用 Everything 语法执行本地回退检索，遇到错误或取消时安全退化为空响应。
    pub fn query(
        &self,
        raw_query: &str,
        limit: u32,
        sort_mode: SortMode,
        enable_pinyin: bool,
        cancel: &AtomicBool,
    ) -> QueryResp {
        self.try_query(raw_query, limit, sort_mode, enable_pinyin, cancel)
            .unwrap_or_else(|_| QueryResp {
                incomplete: self.incomplete.load(Ordering::Acquire),
                ..Default::default()
            })
    }

    /// 返回当前本地目录回退引擎的运行状态摘要。
    pub fn status(&self) -> LocalStatus {
        let status_resp = self.store.read().status_resp();
        let incomplete = self.incomplete.load(Ordering::Acquire)
            || status_resp
                .volumes
                .iter()
                .any(|v| !matches!(v.status, VolumeStatus::InSync));
        LocalStatus {
            watched_dirs: status_resp.volumes.len(),
            total_entries: status_resp.total_entries,
            incomplete,
            volumes: status_resp.volumes,
            loaded_from_snapshot: self.loaded_from_snapshot,
        }
    }

    /// 阻塞等待初次引导或快照对账完成；在 `timeout` 内就绪返回 `true`，超时返回 `false`。
    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.ready_state;
        let mut ready = lock.lock();
        if *ready {
            return true;
        }
        let deadline = Instant::now() + timeout;
        while !*ready {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let wait_res = cv.wait_for(&mut ready, remaining);
            if wait_res.timed_out() && !*ready {
                return false;
            }
        }
        true
    }

    /// 手动触发一次全部根目录的增量对账重扫。
    pub fn trigger_rescan(&self) {
        self.incomplete.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(CoordinatorMsg::Rescan);
    }

    /// 在给定时间预算 `timeout` 内将已就绪且脏变的本地卷快照原子刷盘。
    ///
    /// 返回：`true` 表示快照已处于最新落盘状态（或本次成功写盘）；`false` 表示预算为零、
    /// 无可落盘卷、写盘失败或等待超时（超时时立即置位取消并分离工作线程，不阻塞调用方）。
    pub fn flush_snapshot(&self, timeout: Duration) -> bool {
        if timeout.is_zero() {
            return false;
        }
        if self.volume_snapshots.is_empty() {
            return true;
        }
        let any_missing = self
            .volume_snapshots
            .iter()
            .any(|(_, p)| !p.as_os_str().is_empty() && !p.is_file());
        if !is_snapshot_dirty(&self.mutation_gen, &self.flushed_gen) && !any_missing {
            return true;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let store = Arc::clone(&self.store);
        let volume_snapshots = self.volume_snapshots.clone();
        let write_lock = Arc::clone(&self.snapshot_write_lock);
        let mutation_gen = Arc::clone(&self.mutation_gen);
        let flushed_gen = Arc::clone(&self.flushed_gen);
        let (done_tx, done_rx) = mpsc::channel();
        let Ok(handle) = thread::Builder::new()
            .name("filesearch-local-snap".to_string())
            .spawn(move || {
                let saved = write_snapshots_serialized(
                    &store,
                    &volume_snapshots,
                    &write_lock,
                    &mutation_gen,
                    &flushed_gen,
                    &worker_cancel,
                    true,
                );
                let _ = done_tx.send(saved);
            })
        else {
            return false;
        };

        await_flush_worker(done_rx, &cancel, handle, timeout)
    }
}

/// 在串行写锁 [`snapshot_write_lock`] 保护下捕获并原子写入全部就绪卷的磁盘快照。
///
/// 入参：
/// - `store`：共享多卷索引容器（仅在内存编码阶段持短读锁，压缩写盘全程不持索引锁）；
/// - `volume_snapshots`：`(VolumeKey, PathBuf)` 目标快照路径表；
/// - `snapshot_write_lock`：串行化刷盘的共享互斥锁；
/// - `mutation_gen` / `flushed_gen`：单调变更代数与已落盘代数（避免写盘期间并发变更导致脏标记丢失）；
/// - `cancel`：取消令牌；
/// - `allow_missing_rewrite`：当目标快照文件缺失时即使 `flushed_gen >= mutation_gen` 也强制补写。
///
/// 返回：`true` 表示本次已成功落盘（或无须写盘且文件齐备），`false` 表示无可写卷、被取消或写盘出错。
fn write_snapshots_serialized(
    store: &RwLock<IndexStore>,
    volume_snapshots: &[(VolumeKey, PathBuf)],
    snapshot_write_lock: &Mutex<()>,
    mutation_gen: &AtomicU64,
    flushed_gen: &AtomicU64,
    cancel: &AtomicBool,
    allow_missing_rewrite: bool,
) -> bool {
    let _write_guard = snapshot_write_lock.lock();
    if cancel.load(Ordering::Acquire) {
        return false;
    }
    let any_missing = allow_missing_rewrite
        && volume_snapshots
            .iter()
            .any(|(_, p)| !p.as_os_str().is_empty() && !p.is_file());
    if !is_snapshot_dirty(mutation_gen, flushed_gen) && !any_missing {
        return true;
    }

    // 在首卷编码之前捕获单调变更代数，确保逐卷短锁刷盘期间发生的任意并发变更都能保守维持脏状态。
    let captured_gen = mutation_gen.load(Ordering::Acquire);
    let mut wrote_any = false;
    let mut all_ok = true;

    for (key, path) in volume_snapshots {
        if path.as_os_str().is_empty() {
            continue;
        }
        if cancel.load(Ordering::Acquire) {
            all_ok = false;
            break;
        }
        let encoded = {
            let guard = store.read();
            let Some(vol) = guard.get(key) else {
                continue;
            };
            if !matches!(vol.status(), VolumeStatus::InSync) {
                continue;
            }
            let Some(cursor) = vol.cursor() else {
                continue;
            };
            match encode_snapshot(&cursor, vol) {
                Ok(encoded) => encoded,
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "failed to encode local snapshot");
                    all_ok = false;
                    continue;
                }
            }
        };
        if cancel.load(Ordering::Acquire) {
            drop(encoded);
            all_ok = false;
            break;
        }
        match write_encoded_atomic(path, &encoded, FAST_COMPRESSION_LEVEL, Some(cancel)) {
            Ok(true) => {
                wrote_any = true;
            }
            Ok(false) => {
                all_ok = false;
                drop(encoded);
                break;
            }
            Err(err) => {
                warn!(path = %path.display(), error = %err, "failed to flush local snapshot");
                all_ok = false;
            }
        }
        drop(encoded);
    }

    if !wrote_any {
        return false;
    }
    if all_ok {
        flushed_gen.fetch_max(captured_gen, Ordering::Release);
    }
    all_ok
}

/// 等待快照刷盘工作线程在 `timeout` 内汇报完成状态；若超时则立即置位取消并分离线程句柄，
/// 避免 `handle.join()` 在停机预算之外无限阻塞调用线程。
fn await_flush_worker(
    done_rx: mpsc::Receiver<bool>,
    cancel: &AtomicBool,
    handle: JoinHandle<()>,
    timeout: Duration,
) -> bool {
    match done_rx.recv_timeout(timeout) {
        Ok(saved) => {
            let _ = handle.join();
            saved
        }
        Err(_) => {
            cancel.store(true, Ordering::Release);
            drop(handle);
            false
        }
    }
}

impl Drop for LocalIndexEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(CoordinatorMsg::Shutdown);
        {
            let (lock, cv) = &*self.ready_state;
            let _guard = lock.lock();
            cv.notify_all();
        }
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }
}

/// 后台协调线程与主引擎实例之间共享的状态句柄组。
struct CoordinatorShared {
    /// 多卷共享索引容器。
    store: Arc<RwLock<IndexStore>>,
    /// 串行化快照写盘的共享互斥锁。
    snapshot_write_lock: Arc<Mutex<()>>,
    /// 协作停止标记。
    stop: Arc<AtomicBool>,
    /// 初始构建/重扫未完成标记。
    incomplete: Arc<AtomicBool>,
    /// 单调递增的索引变更代数。
    mutation_gen: Arc<AtomicU64>,
    /// 已成功落盘的最大变更代数。
    flushed_gen: Arc<AtomicU64>,
    /// 初次扫描就绪通知原语。
    ready_state: Arc<(Mutex<bool>, Condvar)>,
}

/// 后台协调主循环：完成初次全量建库或快照对账，随后通过单一消息通道零轮询阻塞消费增量监听事件与控制指令。
///
/// 参数：`volumes` 为活动卷列表；`excludes` 为排除匹配器；`roots_hash` 为规范化根集合哈希；
/// `loaded_from_snapshot` 标记是否从冷启快照恢复；`raw_watch` 为可选目录监听句柄；
/// `msg_rx` 为统一 [`CoordinatorMsg`] 通道接收端；`shared` 为共享运行态句柄组。
fn coordinator_loop(
    volumes: Vec<ActiveVolume>,
    excludes: ExcludeMatcher,
    roots_hash: [u8; 32],
    loaded_from_snapshot: bool,
    raw_watch: Option<RawWatchHandle>,
    msg_rx: mpsc::Receiver<CoordinatorMsg>,
    shared: CoordinatorShared,
) {
    let CoordinatorShared {
        store,
        snapshot_write_lock,
        stop,
        incomplete,
        mutation_gen,
        flushed_gen,
        ready_state,
    } = shared;
    if loaded_from_snapshot {
        reconcile_volumes(
            &volumes,
            &excludes,
            roots_hash,
            &store,
            &stop,
            &mutation_gen,
        );
    } else {
        bootstrap_volumes(
            &volumes,
            &excludes,
            roots_hash,
            &store,
            &stop,
            &mutation_gen,
        );
    }

    if !stop.load(Ordering::Acquire) {
        incomplete.store(false, Ordering::Release);
    }
    {
        let (lock, cv) = &*ready_state;
        *lock.lock() = true;
        cv.notify_all();
    }

    if stop.load(Ordering::Acquire) {
        return;
    }

    let Some(_watch_handle) = raw_watch else {
        // 无文件系统监听时零轮询阻塞等待 Rescan / Shutdown 指令。
        while !stop.load(Ordering::Acquire) {
            match msg_rx.recv() {
                Ok(CoordinatorMsg::Rescan) => {
                    reconcile_volumes(
                        &volumes,
                        &excludes,
                        roots_hash,
                        &store,
                        &stop,
                        &mutation_gen,
                    );
                    incomplete.store(false, Ordering::Release);
                }
                Ok(CoordinatorMsg::Watch(_)) => {}
                Ok(CoordinatorMsg::Shutdown) | Err(_) => break,
            }
        }
        return;
    };

    let watched_roots: Vec<WatchedRoot> = volumes
        .iter()
        .map(|v| WatchedRoot {
            root: v.spec.root_path.clone(),
            canonical_root: v.spec.canonical_root.clone(),
            volume_key: v.spec.volume_key,
            tracker: Arc::clone(&v.tracker),
        })
        .collect();
    let mut translator = EventTranslator::new(
        watched_roots,
        excludes.clone(),
        Arc::clone(&stop),
        Arc::clone(&mutation_gen),
    );
    let mut last_dirty_at: Option<Instant> = None;
    let mut compact_due_at: Option<Instant> =
        loaded_from_snapshot.then(|| Instant::now() + PERIODIC_COMPACT_INTERVAL);
    let mut pending_rescan = false;

    while !stop.load(Ordering::Acquire) {
        if pending_rescan {
            pending_rescan = false;
            // 清除重扫前遗留的未配对重命名源，防止对账完成后误删仍存在的文件。
            translator.clear_pending_rename();
            match drain_stale_watch_events(&msg_rx) {
                DrainOutcome::Shutdown => return,
                DrainOutcome::Rescan => pending_rescan = true,
                DrainOutcome::Continue => {}
            }
            reconcile_volumes(
                &volumes,
                &excludes,
                roots_hash,
                &store,
                &stop,
                &mutation_gen,
            );
            incomplete.store(false, Ordering::Release);
            let now = Instant::now();
            last_dirty_at = Some(now);
            compact_due_at = Some(now + PERIODIC_COMPACT_INTERVAL);
            continue;
        }

        let now = Instant::now();
        let rename_deadline = translator.next_deadline();
        let flush_deadline = if is_snapshot_dirty(&mutation_gen, &flushed_gen) {
            last_dirty_at.map(|t| (t + BACKGROUND_FLUSH_IDLE).saturating_duration_since(now))
        } else {
            None
        };
        let compact_deadline = compact_due_at.map(|t| t.saturating_duration_since(now));
        let next_deadline = [rename_deadline, flush_deadline, compact_deadline]
            .into_iter()
            .flatten()
            .min();

        let mut batch_outcome = BatchApplyOutcome::default();
        match recv_coalesced_events(&msg_rx, &stop, next_deadline) {
            RecvOutcome::Events(batch) => {
                batch_outcome.merge(translator.process_batch(batch, &store));
            }
            RecvOutcome::Timeout => {}
            RecvOutcome::Rescan => {
                pending_rescan = true;
                continue;
            }
            RecvOutcome::Shutdown => break,
        }
        batch_outcome.merge(translator.flush_expired_rename(&store));

        if batch_outcome.mutated || batch_outcome.sync_lost {
            let now = Instant::now();
            last_dirty_at = Some(now);
            compact_due_at.get_or_insert(now + PERIODIC_COMPACT_INTERVAL);

            if batch_outcome.sync_lost {
                incomplete.store(true, Ordering::Release);
                translator.clear_pending_rename();
                match drain_stale_watch_events(&msg_rx) {
                    DrainOutcome::Shutdown => return,
                    DrainOutcome::Rescan => pending_rescan = true,
                    DrainOutcome::Continue => {}
                }
                reconcile_volumes(
                    &volumes,
                    &excludes,
                    roots_hash,
                    &store,
                    &stop,
                    &mutation_gen,
                );
                incomplete.store(false, Ordering::Release);
                let now = Instant::now();
                last_dirty_at = Some(now);
                compact_due_at = Some(now + PERIODIC_COMPACT_INTERVAL);
            }
        } else {
            if compact_due_at.is_some_and(|t| Instant::now() >= t) {
                for vol in &volumes {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    maybe_compact_volume(&store, &vol.spec.volume_key);
                }
                compact_due_at = None;
            }
            if is_snapshot_dirty(&mutation_gen, &flushed_gen)
                && last_dirty_at.is_some_and(|t| t.elapsed() >= BACKGROUND_FLUSH_IDLE)
            {
                flush_idle_snapshots(
                    &volumes,
                    &store,
                    &snapshot_write_lock,
                    &stop,
                    &mutation_gen,
                    &flushed_gen,
                );
                last_dirty_at = None;
            }
        }
    }
}

/// 首次无快照启动：使用并行 LIFO 目录遍历器分批全量构建每个活动根目录索引并进入 `InSync`（跳过 `seen_ids` 且仅临时缓存目录）。
fn bootstrap_volumes(
    volumes: &[ActiveVolume],
    excludes: &ExcludeMatcher,
    roots_hash: [u8; 32],
    store: &RwLock<IndexStore>,
    stop: &Arc<AtomicBool>,
    mutation_gen: &AtomicU64,
) {
    for vol in volumes {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut stream) = LocalBootstrapStream::new_cold(
            vol.spec.root_path.clone(),
            excludes,
            roots_hash,
            Arc::clone(&vol.tracker),
            Arc::clone(stop),
        ) else {
            let mut guard = store.write();
            if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                idx.set_status(VolumeStatus::InSync);
            }
            continue;
        };

        while let Ok(Some(batch)) = stream.next_batch() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let mut guard = store.write();
            if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                idx.apply_bootstrap_batch(&batch.records);
                bump_mutation_gen(mutation_gen);
            }
        }

        if stop.load(Ordering::Acquire) {
            return;
        }

        let (_, cursor) = Box::new(stream)
            .into_cursor()
            .unwrap_or_else(|_| (ROOT_ENTRY_ID, current_local_cursor(roots_hash)));
        {
            let mut guard = store.write();
            if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                idx.finish_bootstrap(Some(cursor));
                #[cfg(windows)]
                idx.settle_column(Column::Attributes);
                bump_mutation_gen(mutation_gen);
            }
        }
        info!(
            root = %vol.spec.root_path.display(),
            "local fallback volume bootstrap finished"
        );
    }
}

/// 快照恢复对账或手动/断链重扫：通过 `VolumeIndex::find_child` 流式复用既有 `EntryId` 遍历磁盘，
/// 以短写锁增量应用差异并按后序差集清理已删除条目，需要时在锁外规划紧缩。
fn reconcile_volumes(
    volumes: &[ActiveVolume],
    excludes: &ExcludeMatcher,
    roots_hash: [u8; 32],
    store: &Arc<RwLock<IndexStore>>,
    stop: &Arc<AtomicBool>,
    mutation_gen: &AtomicU64,
) {
    for vol in volumes {
        if stop.load(Ordering::Acquire) {
            return;
        }
        if !is_existing_dir(&vol.spec.root_path) {
            let removed_ids = {
                let guard = store.read();
                if let Some(idx) = guard.get(&vol.spec.volume_key) {
                    let mut ids = idx.collect_subtree_ids_post_order(idx.root());
                    ids.extend(idx.collect_subtree_ids_post_order(idx.lost_found()));
                    ids
                } else {
                    Vec::new()
                }
            };
            vol.tracker.lock().clear_unwalked();
            for chunk in removed_ids.chunks(WRITE_BATCH_CHUNK) {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let mut guard = store.write();
                if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                    for &eid in chunk {
                        idx.apply_delta(VolumeDelta::Remove { entry_id: eid });
                    }
                    bump_mutation_gen(mutation_gen);
                }
            }
            {
                let mut guard = store.write();
                if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                    idx.set_cursor(Some(current_local_cursor(roots_hash)));
                    idx.set_status(VolumeStatus::InSync);
                    #[cfg(windows)]
                    idx.settle_column(Column::Attributes);
                    bump_mutation_gen(mutation_gen);
                }
            }
            maybe_compact_volume(store, &vol.spec.volume_key);
            continue;
        }

        let Ok(mut stream) = LocalBootstrapStream::new_reconcile(
            vol.spec.root_path.clone(),
            excludes,
            roots_hash,
            Arc::clone(&vol.tracker),
            Arc::clone(store),
            vol.spec.volume_key,
            Arc::clone(stop),
        ) else {
            continue;
        };

        // 逐批流式比对并按短写锁增量提交，避免整卷缓冲到巨型 Vec 或长时间独占写锁。
        let mut any_changed = false;
        while let Ok(Some(batch)) = stream.next_batch() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let mut batch_changed = false;
            {
                let mut guard = store.write();
                if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                    for rec in &batch.records {
                        if rec.entry_id == ROOT_ENTRY_ID {
                            continue;
                        }
                        if record_differs_from_index(idx, rec) {
                            idx.apply_delta(VolumeDelta::Upsert(rec.clone()));
                            batch_changed = true;
                        }
                    }
                    if batch_changed {
                        bump_mutation_gen(mutation_gen);
                    }
                }
            }
            any_changed |= batch_changed;
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        let seen_ids = stream.into_seen_ids().unwrap_or_default();

        // 直接从唯一权威 VolumeIndex 按后序收集全部非合成条目并差集保留磁盘已消失项（天然子先于父且无重复）。
        let stale_ids = {
            let guard = store.read();
            if let Some(idx) = guard.get(&vol.spec.volume_key) {
                let mut ids = idx.collect_subtree_ids_post_order(idx.root());
                ids.extend(idx.collect_subtree_ids_post_order(idx.lost_found()));
                ids.retain(|id| !seen_ids.contains(id));
                ids
            } else {
                Vec::new()
            }
        };
        vol.tracker.lock().clear_unwalked();

        if !stale_ids.is_empty() {
            any_changed = true;
            for chunk in stale_ids.chunks(WRITE_BATCH_CHUNK) {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let mut guard = store.write();
                if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                    for &eid in chunk {
                        idx.apply_delta(VolumeDelta::Remove { entry_id: eid });
                    }
                    bump_mutation_gen(mutation_gen);
                }
            }
        }

        let cursor = current_local_cursor(roots_hash);
        {
            let mut guard = store.write();
            if let Some(idx) = guard.get_mut(&vol.spec.volume_key) {
                #[cfg(windows)]
                if idx.columns().contains(Column::Attributes)
                    && !idx.settled_columns().contains(Column::Attributes)
                {
                    idx.settle_column(Column::Attributes);
                    any_changed = true;
                }
                idx.set_cursor(Some(cursor));
                idx.set_status(VolumeStatus::InSync);
                if any_changed {
                    bump_mutation_gen(mutation_gen);
                }
            }
        }
        maybe_compact_volume(store, &vol.spec.volume_key);
    }
}

/// 当指定卷触发名池碎片率或目录大小重算阈值时，在读锁下规划紧缩并在短写锁内原子交换旧缓冲区。
///
/// 入参：`store` 为共享多卷索引容器，`volume_key` 为目标卷标识。
fn maybe_compact_volume(store: &RwLock<IndexStore>, volume_key: &VolumeKey) {
    let plan = {
        let guard = store.read();
        let Some(idx) = guard.get(volume_key) else {
            return;
        };
        if !idx.should_compact() {
            return;
        }
        idx.plan_compaction()
    };
    let Some(plan) = plan else {
        return;
    };
    let old_buffers = {
        let mut guard = store.write();
        guard
            .get_mut(volume_key)
            .map(|idx| idx.apply_compaction(plan))
    };
    // 显式在写锁释放后归还旧缓冲区内存。
    drop(old_buffers);
}

/// 比较扫描记录与索引现存槽位是否不一致，避免冷启对账对未变更条目做无意义重写。
fn record_differs_from_index(index: &VolumeIndex, rec: &EntryRecord) -> bool {
    let Some(entry_idx) = index.head_of(Frn(rec.entry_id.0)) else {
        return true;
    };
    let view = index.entry(entry_idx);
    if view.is_dir() != rec.is_dir || view.name() != rec.name.as_bytes() {
        return true;
    }
    if !rec.is_dir && view.size() != rec.size {
        return true;
    }
    if view.mtime() != rec.modified_ft {
        return true;
    }
    #[cfg(windows)]
    if index.columns().contains(Column::Attributes)
        && let Some(raw_attr) = rec.attributes
        && view.attrib()
            != Some(filesearch_core::index::columns::as_kept(
                raw_attr, rec.is_dir,
            ))
    {
        return true;
    }
    let parent_idx = view.parent();
    let expected_parent_frn = if parent_idx == index.root() {
        index.root_entry_id().0
    } else if parent_idx == NIL {
        0
    } else {
        index.entry(parent_idx).frn().0
    };
    expected_parent_frn != rec.parent_id.0
}

/// 空闲期间在后台线程执行一次串行化的快速原子快照刷新。
fn flush_idle_snapshots(
    volumes: &[ActiveVolume],
    store: &RwLock<IndexStore>,
    snapshot_write_lock: &Mutex<()>,
    stop: &AtomicBool,
    mutation_gen: &AtomicU64,
    flushed_gen: &AtomicU64,
) {
    let volume_snapshots: Vec<(VolumeKey, PathBuf)> = volumes
        .iter()
        .map(|v| (v.spec.volume_key, v.snapshot_path.clone()))
        .collect();
    let _ = write_snapshots_serialized(
        store,
        &volume_snapshots,
        snapshot_write_lock,
        mutation_gen,
        flushed_gen,
        stop,
        false,
    );
}

/// 构造当前 Unix 秒级时间戳对应的 [`SyncCursor::LocalWatch`]。
fn current_local_cursor(roots_hash: [u8; 32]) -> SyncCursor {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    SyncCursor::LocalWatch {
        roots_hash,
        snapshot_unix_secs: now_unix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filesearch_core::EntryId;
    use std::fs;
    use std::time::Instant;
    use tempfile::TempDir;

    fn create_dir_cycle(link_path: &Path, target_path: &Path) {
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link_path.to_string_lossy(),
                    &target_path.to_string_lossy(),
                ])
                .status()
                .expect("spawn mklink /J");
            assert!(status.success(), "mklink /J failed: {status}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target_path, link_path).expect("create symlink cycle");
        }
    }

    #[test]
    fn local_engine_indexes_directory_honors_excludes_skips_missing_roots_and_runs_everything_syntax()
     {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("node_modules")).unwrap();

        fs::write(root.join("docs").join("report.pdf"), b"pdf-data").unwrap();
        fs::write(root.join("docs").join("draft_report.pdf"), b"draft").unwrap();
        fs::write(root.join("docs").join("notes.txt"), b"notes").unwrap();
        fs::write(root.join(".git").join("HEAD"), b"ref: refs/heads/main").unwrap();
        fs::write(root.join("node_modules").join("a.js"), b"console.log(1)").unwrap();

        let missing_root = temp.path().join("does_not_exist_root");
        let snap_path = temp.path().join("cache").join("local.zlfs.zst");

        let engine = LocalIndexEngine::start(
            vec![root.clone(), missing_root],
            vec![".git".to_string(), "node_modules".to_string()],
            snap_path,
        );
        assert!(
            engine.wait_ready(Duration::from_secs(5)),
            "initial scan should finish within 5s"
        );

        let status = engine.status();
        assert!(!status.incomplete);
        assert_eq!(status.watched_dirs, 1);

        let cancel = AtomicBool::new(false);
        let pdf_resp = engine.query(
            "ext:pdf !draft",
            50,
            SortMode::LauncherRelevance,
            false,
            &cancel,
        );
        assert!(!pdf_resp.incomplete);
        assert_eq!(pdf_resp.hits.len(), 1);
        assert_eq!(pdf_resp.hits[0].name, "report.pdf");
        assert!(pdf_resp.hits[0].path.ends_with("report.pdf"));

        let head_resp = engine.query("HEAD", 50, SortMode::LauncherRelevance, false, &cancel);
        assert!(
            head_resp.hits.is_empty(),
            ".git/HEAD must be excluded, got {:?}",
            head_resp.hits
        );

        let js_resp = engine.query("a.js", 50, SortMode::LauncherRelevance, false, &cancel);
        assert!(
            js_resp.hits.is_empty(),
            "node_modules/a.js must be excluded, got {:?}",
            js_resp.hits
        );
    }

    #[test]
    fn local_engine_handles_symlink_cycles_without_hanging() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("real.txt"), b"ok").unwrap();
        let cycle_link = sub.join("loop_back");
        create_dir_cycle(&cycle_link, &root);

        let snap_path = temp.path().join("cycle.zlfs.zst");
        let started = Instant::now();
        let engine = LocalIndexEngine::start(vec![root], Vec::new(), snap_path);
        assert!(
            engine.wait_ready(Duration::from_secs(2)),
            "symlink cycle walk must complete within 2s"
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        let status = engine.status();
        assert!(!status.incomplete);
        assert!(status.total_entries >= 2 && status.total_entries < 20);

        let cancel = AtomicBool::new(false);
        let resp = engine.query("real.txt", 10, SortMode::LauncherRelevance, false, &cancel);
        assert_eq!(resp.hits.len(), 1);

        let _ = fs::remove_dir(&cycle_link);
    }

    #[test]
    fn local_engine_applies_live_create_rename_delete_events() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        fs::write(root.join("initial.txt"), b"hello").unwrap();

        let snap_path = temp.path().join("live.zlfs.zst");
        let engine = LocalIndexEngine::start(vec![root.clone()], Vec::new(), snap_path);
        assert!(engine.wait_ready(Duration::from_secs(5)));

        let cancel = AtomicBool::new(false);

        let created = root.join("created_live.txt");
        fs::write(&created, b"new content").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let r = engine.query(
                "created_live.txt",
                10,
                SortMode::LauncherRelevance,
                false,
                &cancel,
            );
            if r.hits.len() == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for live create event"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        let renamed = root.join("renamed_live.txt");
        fs::rename(&created, &renamed).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let old_r = engine.query(
                "created_live.txt",
                10,
                SortMode::LauncherRelevance,
                false,
                &cancel,
            );
            let new_r = engine.query(
                "renamed_live.txt",
                10,
                SortMode::LauncherRelevance,
                false,
                &cancel,
            );
            if old_r.hits.is_empty() && new_r.hits.len() == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for live rename event"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        fs::remove_file(&renamed).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let r = engine.query(
                "renamed_live.txt",
                10,
                SortMode::LauncherRelevance,
                false,
                &cancel,
            );
            if r.hits.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for live delete event"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn local_engine_reuses_snapshot_reconciles_offline_changes_and_supports_multi_root_queries() {
        let temp = TempDir::new().expect("create tempdir");
        let root_a = temp.path().join("root_a");
        let root_b = temp.path().join("root_b");
        fs::create_dir_all(root_a.join("docs")).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        fs::write(root_a.join("docs").join("alpha.pdf"), vec![b'x'; 2048]).unwrap();
        fs::write(root_a.join("docs").join("gone_offline.txt"), b"bye").unwrap();
        fs::write(root_b.join("beta.md"), b"markdown").unwrap();

        let snap_path = temp.path().join("cache").join("local.zlfs.zst");
        let roots = vec![root_a.clone(), root_b.clone()];
        let excludes = vec![".git".to_string()];

        {
            let engine =
                LocalIndexEngine::start(roots.clone(), excludes.clone(), snap_path.clone());
            assert!(engine.wait_ready(Duration::from_secs(5)));
            assert!(!engine.flush_snapshot(Duration::ZERO));
            assert!(engine.flush_snapshot(Duration::from_secs(2)));
            assert!(snap_path.is_file(), "primary snapshot file must exist");
        }

        // 模拟离线期间的磁盘增删。
        fs::remove_file(root_a.join("docs").join("gone_offline.txt")).unwrap();
        fs::write(root_b.join("added_offline.pdf"), vec![b'y'; 4096]).unwrap();

        // 以相同配置重启：应立即从快照恢复并在后台对账。
        let engine2 = LocalIndexEngine::start(roots.clone(), excludes, snap_path.clone());
        let st_initial = engine2.status();
        assert!(st_initial.loaded_from_snapshot);
        let cancel = AtomicBool::new(false);
        let immediate = engine2.query("alpha.pdf", 10, SortMode::LauncherRelevance, false, &cancel);
        assert_eq!(immediate.hits.len(), 1);

        assert!(engine2.wait_ready(Duration::from_secs(5)));
        let st_ready = engine2.status();
        assert!(!st_ready.incomplete);
        assert_eq!(st_ready.watched_dirs, 2);

        // 验证离线删除已清理、离线新增已补齐，且 Everything 语法（size / dm / | / path）跨多根正常。
        assert!(
            engine2
                .query(
                    "gone_offline.txt",
                    10,
                    SortMode::LauncherRelevance,
                    false,
                    &cancel
                )
                .hits
                .is_empty()
        );
        let added = engine2.query(
            "ext:pdf size:>3kb dm:today",
            10,
            SortMode::LauncherRelevance,
            false,
            &cancel,
        );
        assert_eq!(added.hits.len(), 1);
        assert_eq!(added.hits[0].name, "added_offline.pdf");

        let multi = engine2.query(
            "alpha.pdf | beta.md",
            10,
            SortMode::LauncherRelevance,
            false,
            &cancel,
        );
        assert_eq!(multi.hits.len(), 2);

        let scoped = engine2.query(
            "path:root_a\\docs ext:pdf",
            10,
            SortMode::LauncherRelevance,
            false,
            &cancel,
        );
        assert_eq!(scoped.hits.len(), 1);
        assert_eq!(scoped.hits[0].name, "alpha.pdf");

        drop(engine2);

        // 排除列表变更应使旧快照失效并按新排除目录重扫。
        let engine3 = LocalIndexEngine::start(
            roots,
            vec![".git".to_string(), "docs".to_string()],
            snap_path,
        );
        assert!(!engine3.status().loaded_from_snapshot);
        assert!(engine3.wait_ready(Duration::from_secs(5)));
        assert!(
            engine3
                .query("alpha.pdf", 10, SortMode::LauncherRelevance, false, &cancel)
                .hits
                .is_empty()
        );
    }

    #[test]
    fn local_engine_honors_enable_pinyin_switch() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        fs::write(root.join("2026年度报告.pdf"), b"pdf").unwrap();
        fs::write(root.join("bg.txt"), b"txt").unwrap();

        let snap_path = temp.path().join("pinyin.zlfs.zst");
        let engine = LocalIndexEngine::start(vec![root], Vec::new(), snap_path);
        assert!(engine.wait_ready(Duration::from_secs(5)));

        let cancel = AtomicBool::new(false);
        let off = engine.query("bg", 10, SortMode::LauncherRelevance, false, &cancel);
        assert_eq!(off.hits.len(), 1);
        assert_eq!(off.hits[0].name, "bg.txt");
        assert!(!off.hits[0].matched_via_pinyin);

        let on = engine.query("bg", 10, SortMode::LauncherRelevance, true, &cancel);
        assert_eq!(on.hits.len(), 2);
        assert_eq!(on.hits[0].name, "bg.txt");
        assert!(!on.hits[0].matched_via_pinyin);
        assert_eq!(on.hits[1].name, "2026年度报告.pdf");
        assert!(on.hits[1].matched_via_pinyin);
        assert!(on.hits[0].match_score > on.hits[1].match_score);
    }

    #[test]
    fn flush_snapshot_detaches_slow_worker_on_timeout_without_blocking() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel::<bool>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            // 模拟停机期间慢盘阻塞，即使超时也不应阻塞调用方 join。
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            let _ = done_tx.send(false);
        });

        let started = Instant::now();
        let saved = await_flush_worker(done_rx, &cancel, handle, Duration::from_millis(25));
        let elapsed = started.elapsed();
        let _ = release_tx.send(());

        assert!(!saved, "timed-out flush must return false");
        assert!(
            cancel.load(Ordering::Acquire),
            "timed-out flush must set cancel flag"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "timed-out flush must detach instead of blocking on join (elapsed={elapsed:?})"
        );
    }

    #[test]
    fn resolve_local_to_utc_steps_forward_across_dst_spring_forward_gap() {
        use chrono::{FixedOffset, LocalResult, NaiveDate, NaiveDateTime};

        /// 仅限测试使用的模拟夏令时时区：2026-03-08 02:00:00 本地时间前跳至 03:00:00（UTC-5 -> UTC-4）。
        #[derive(Clone, Copy, Debug)]
        struct SpringForwardTestTz;

        impl TimeZone for SpringForwardTestTz {
            type Offset = FixedOffset;

            fn from_offset(_offset: &Self::Offset) -> Self {
                Self
            }

            fn offset_from_local_date(
                &self,
                local: &NaiveDate,
            ) -> chrono::MappedLocalTime<Self::Offset> {
                let transition_date = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
                let off = if *local < transition_date {
                    FixedOffset::west_opt(5 * 3600).unwrap()
                } else {
                    FixedOffset::west_opt(4 * 3600).unwrap()
                };
                LocalResult::Single(off)
            }

            fn offset_from_local_datetime(
                &self,
                local: &NaiveDateTime,
            ) -> chrono::MappedLocalTime<Self::Offset> {
                let gap_start = NaiveDate::from_ymd_opt(2026, 3, 8)
                    .unwrap()
                    .and_hms_opt(2, 0, 0)
                    .unwrap();
                let gap_end = NaiveDate::from_ymd_opt(2026, 3, 8)
                    .unwrap()
                    .and_hms_opt(3, 0, 0)
                    .unwrap();
                if *local < gap_start {
                    LocalResult::Single(FixedOffset::west_opt(5 * 3600).unwrap())
                } else if *local < gap_end {
                    LocalResult::None
                } else {
                    LocalResult::Single(FixedOffset::west_opt(4 * 3600).unwrap())
                }
            }

            fn offset_from_utc_date(&self, utc: &NaiveDate) -> Self::Offset {
                let transition_date = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
                if *utc < transition_date {
                    FixedOffset::west_opt(5 * 3600).unwrap()
                } else {
                    FixedOffset::west_opt(4 * 3600).unwrap()
                }
            }

            fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
                let transition_utc = NaiveDate::from_ymd_opt(2026, 3, 8)
                    .unwrap()
                    .and_hms_opt(7, 0, 0)
                    .unwrap();
                if *utc < transition_utc {
                    FixedOffset::west_opt(5 * 3600).unwrap()
                } else {
                    FixedOffset::west_opt(4 * 3600).unwrap()
                }
            }
        }

        let to_local_ft = |y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32| -> i64 {
            let dt = NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, s)
                .unwrap()
                .and_utc();
            unix_ms_to_filetime(dt.timestamp_millis())
        };

        // 跳变边界 UTC 时刻：2026-03-08 07:00:00 UTC（对应本地 03:00:00 UTC-4）。
        let expected_boundary_utc = to_local_ft(2026, 3, 8, 7, 0, 0);

        // 空洞内任意时刻（起始、中段含秒、末尾）均应定位到跳变边界而非返回 None。
        for (h, mi, s) in [(2, 0, 0), (2, 30, 15), (2, 59, 59)] {
            let resolved =
                resolve_local_to_utc(&SpringForwardTestTz, to_local_ft(2026, 3, 8, h, mi, s))
                    .expect("DST spring-forward gap must resolve instead of returning None");
            assert_eq!(resolved, expected_boundary_utc, "gap {h:02}:{mi:02}:{s:02}");
        }

        // 空洞前后的正常时刻保持精确偏移与子毫秒精度。
        let before = to_local_ft(2026, 3, 8, 1, 59, 59) + 1234;
        assert_eq!(
            resolve_local_to_utc(&SpringForwardTestTz, before),
            Some(to_local_ft(2026, 3, 8, 6, 59, 59) + 1234)
        );
        let after = to_local_ft(2026, 3, 8, 3, 0, 1) + 5678;
        assert_eq!(
            resolve_local_to_utc(&SpringForwardTestTz, after),
            Some(to_local_ft(2026, 3, 8, 7, 0, 1) + 5678)
        );
    }

    #[test]
    fn snapshot_generation_preserves_dirty_state_across_concurrent_mutations_and_serializes_writes()
    {
        use filesearch_core::CompactName;

        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), b"hello").unwrap();

        let snap_path = temp.path().join("gen.zlfs.zst");
        let key = VolumeKey::from_bytes([7u8; 16]);
        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(format!("{}\\", root.display()));
        vol.apply_bootstrap(
            &[
                EntryRecord {
                    entry_id: ROOT_ENTRY_ID,
                    parent_id: EntryId(0),
                    name: CompactName::from_utf8(""),
                    is_dir: true,
                    size: None,
                    modified_ft: None,
                    attributes: None,
                },
                EntryRecord {
                    entry_id: EntryId(2),
                    parent_id: ROOT_ENTRY_ID,
                    name: CompactName::from_utf8("a.txt"),
                    is_dir: false,
                    size: Some(5),
                    modified_ft: None,
                    attributes: None,
                },
            ],
            Some(current_local_cursor([9u8; 32])),
        );
        let mut store_inner = IndexStore::new();
        store_inner.insert_volume(key, vol);
        let store = Arc::new(RwLock::new(store_inner));
        let write_lock = Arc::new(Mutex::new(()));
        let mutation_gen = Arc::new(AtomicU64::new(5));
        let flushed_gen = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let targets = vec![(key, snap_path.clone())];

        // 模拟高代数变更并发推进：先刷到 gen=5，再推进到 gen=6，验证仍判定为脏。
        assert!(write_snapshots_serialized(
            &store,
            &targets,
            &write_lock,
            &mutation_gen,
            &flushed_gen,
            &cancel,
            true,
        ));
        assert_eq!(flushed_gen.load(Ordering::Acquire), 5);
        assert!(!is_snapshot_dirty(&mutation_gen, &flushed_gen));

        // 并发刷盘不会因同路径临时文件竞态失败。
        bump_mutation_gen(&mutation_gen);
        assert!(is_snapshot_dirty(&mutation_gen, &flushed_gen));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let store = Arc::clone(&store);
            let targets = targets.clone();
            let write_lock = Arc::clone(&write_lock);
            let mutation_gen = Arc::clone(&mutation_gen);
            let flushed_gen = Arc::clone(&flushed_gen);
            let cancel = Arc::clone(&cancel);
            handles.push(thread::spawn(move || {
                write_snapshots_serialized(
                    &store,
                    &targets,
                    &write_lock,
                    &mutation_gen,
                    &flushed_gen,
                    &cancel,
                    true,
                )
            }));
        }
        for h in handles {
            assert!(h.join().unwrap());
        }
        assert_eq!(flushed_gen.load(Ordering::Acquire), 6);
        assert!(snap_path.is_file());
    }

    #[test]
    fn reconcile_preserves_stable_ids_distinguishes_accented_dirs_and_cleans_offline_subtree_without_orphans()
     {
        use crate::id_map::PATH_CASE_SENSITIVE;

        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let cafe_dir = root.join("cafe");
        let cafe_accent_dir = root.join("caf\u{00E9}");
        let stale_nested = root.join("stale_dir").join("sub");
        fs::create_dir_all(&cafe_dir).unwrap();
        fs::create_dir_all(&cafe_accent_dir).unwrap();
        fs::create_dir_all(&stale_nested).unwrap();
        fs::write(cafe_dir.join("plain.txt"), b"plain").unwrap();
        fs::write(cafe_accent_dir.join("accent.txt"), b"accent").unwrap();
        fs::write(stale_nested.join("gone.txt"), b"gone").unwrap();

        let excludes = ExcludeMatcher::default();
        let (specs, roots_hash) = normalize_roots_and_hash(std::slice::from_ref(&root), &excludes);
        assert_eq!(specs.len(), 1);
        let spec = specs[0].clone();
        let vol_key = spec.volume_key;

        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(&spec.mount_prefix);
        vol.set_folder_sizes(true);
        let mut store_inner = IndexStore::new();
        store_inner.insert_volume(vol_key, vol);
        let store = Arc::new(RwLock::new(store_inner));
        let stop = Arc::new(AtomicBool::new(false));
        let mutation_gen = Arc::new(AtomicU64::new(0));

        let volumes = vec![ActiveVolume {
            spec,
            tracker: Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID))),
            snapshot_path: PathBuf::new(),
        }];

        // 1. 冷启动建库：cafe 与 café 共存且不发生碰撞。
        bootstrap_volumes(
            &volumes,
            &excludes,
            roots_hash,
            &store,
            &stop,
            &mutation_gen,
        );

        let (cafe_id, cafe_accent_id, plain_id, accent_id) = {
            let guard = store.read();
            let vol = guard.get(&vol_key).unwrap();
            let c_idx = vol
                .find_child(vol.root(), b"cafe", PATH_CASE_SENSITIVE)
                .expect("cafe dir must exist");
            let ca_idx = vol
                .find_child(vol.root(), "caf\u{00E9}".as_bytes(), PATH_CASE_SENSITIVE)
                .expect("café dir must exist");
            assert_ne!(c_idx, ca_idx, "cafe and café must be distinct entries");
            let p_idx = vol
                .find_child(c_idx, b"plain.txt", PATH_CASE_SENSITIVE)
                .expect("cafe/plain.txt must exist");
            let a_idx = vol
                .find_child(ca_idx, b"accent.txt", PATH_CASE_SENSITIVE)
                .expect("café/accent.txt must exist");
            (
                EntryId(vol.entry(c_idx).frn().0),
                EntryId(vol.entry(ca_idx).frn().0),
                EntryId(vol.entry(p_idx).frn().0),
                EntryId(vol.entry(a_idx).frn().0),
            )
        };

        // 2. 无磁盘变更执行对账：不推进 mutation_gen，既有 EntryId 全部稳定不变。
        let gen_after_boot = mutation_gen.load(Ordering::Acquire);
        reconcile_volumes(
            &volumes,
            &excludes,
            roots_hash,
            &store,
            &stop,
            &mutation_gen,
        );
        assert_eq!(
            mutation_gen.load(Ordering::Acquire),
            gen_after_boot,
            "unchanged reconcile must not bump mutation_gen"
        );

        // 3. 离线删除嵌套目录 stale_dir 并新增 cafe/added.txt：对账后无孤儿且既有 ID 不变。
        fs::remove_dir_all(root.join("stale_dir")).unwrap();
        fs::write(cafe_dir.join("added.txt"), b"added").unwrap();
        reconcile_volumes(
            &volumes,
            &excludes,
            roots_hash,
            &store,
            &stop,
            &mutation_gen,
        );

        let guard = store.read();
        let vol = guard.get(&vol_key).unwrap();
        assert!(
            !vol.has_orphans(),
            "offline subtree cleanup must leave zero orphans"
        );
        assert_eq!(
            vol.find_child(vol.root(), b"stale_dir", PATH_CASE_SENSITIVE),
            None
        );

        let c_idx = vol
            .find_child(vol.root(), b"cafe", PATH_CASE_SENSITIVE)
            .unwrap();
        let ca_idx = vol
            .find_child(vol.root(), "caf\u{00E9}".as_bytes(), PATH_CASE_SENSITIVE)
            .unwrap();
        let p_idx = vol
            .find_child(c_idx, b"plain.txt", PATH_CASE_SENSITIVE)
            .unwrap();
        let a_idx = vol
            .find_child(ca_idx, b"accent.txt", PATH_CASE_SENSITIVE)
            .unwrap();
        let added_idx = vol
            .find_child(c_idx, b"added.txt", PATH_CASE_SENSITIVE)
            .expect("offline added.txt must be indexed under cafe");

        assert_eq!(EntryId(vol.entry(c_idx).frn().0), cafe_id);
        assert_eq!(EntryId(vol.entry(ca_idx).frn().0), cafe_accent_id);
        assert_eq!(EntryId(vol.entry(p_idx).frn().0), plain_id);
        assert_eq!(EntryId(vol.entry(a_idx).frn().0), accent_id);
        assert_ne!(EntryId(vol.entry(added_idx).frn().0), plain_id);
        assert_eq!(
            vol.entry_count(),
            5,
            "cafe, café, plain.txt, accent.txt, added.txt"
        );
    }

    #[test]
    fn reconcile_flat_directory_across_batches_stays_linear_and_preserves_existing_ids() {
        use crate::id_map::PATH_CASE_SENSITIVE;

        const INITIAL_FILES: usize = 2500;
        const EXTRA_FILES: usize = 2500;
        const REMOVED_FILES: usize = 10;

        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let flat_dir = root.join("big_flat");
        fs::create_dir_all(&flat_dir).unwrap();
        for i in 0..INITIAL_FILES {
            fs::write(flat_dir.join(format!("item_{i:04}.txt")), b"init").unwrap();
        }

        let excludes = ExcludeMatcher::default();
        let (specs, roots_hash) = normalize_roots_and_hash(std::slice::from_ref(&root), &excludes);
        let spec = specs[0].clone();
        let vol_key = spec.volume_key;

        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(&spec.mount_prefix);
        vol.set_folder_sizes(true);
        let mut store_inner = IndexStore::new();
        store_inner.insert_volume(vol_key, vol);
        let store = Arc::new(RwLock::new(store_inner));
        let stop = Arc::new(AtomicBool::new(false));
        let mutation_gen = Arc::new(AtomicU64::new(0));
        let volumes = vec![ActiveVolume {
            spec,
            tracker: Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID))),
            snapshot_path: PathBuf::new(),
        }];

        bootstrap_volumes(
            &volumes,
            &excludes,
            roots_hash,
            &store,
            &stop,
            &mutation_gen,
        );

        let (flat_dir_id, sample_first_id, sample_last_id) = {
            let guard = store.read();
            let vol = guard.get(&vol_key).unwrap();
            let d_idx = vol
                .find_child(vol.root(), b"big_flat", PATH_CASE_SENSITIVE)
                .unwrap();
            let first_idx = vol
                .find_child(d_idx, b"item_0010.txt", PATH_CASE_SENSITIVE)
                .unwrap();
            let last_idx = vol
                .find_child(d_idx, b"item_2499.txt", PATH_CASE_SENSITIVE)
                .unwrap();
            (
                EntryId(vol.entry(d_idx).frn().0),
                EntryId(vol.entry(first_idx).frn().0),
                EntryId(vol.entry(last_idx).frn().0),
            )
        };

        // 离线删旧 10 个并新增 2,500 个文件（总计 4,990 文件，跨过 4096 单批上限），验证跨批对账仍为 O(N)。
        for i in 0..REMOVED_FILES {
            fs::remove_file(flat_dir.join(format!("item_{i:04}.txt"))).unwrap();
        }
        for i in INITIAL_FILES..(INITIAL_FILES + EXTRA_FILES) {
            fs::write(flat_dir.join(format!("item_{i:04}.txt")), b"extra").unwrap();
        }

        reconcile_volumes(
            &volumes,
            &excludes,
            roots_hash,
            &store,
            &stop,
            &mutation_gen,
        );

        let guard = store.read();
        let vol = guard.get(&vol_key).unwrap();
        let d_idx = vol
            .find_child(vol.root(), b"big_flat", PATH_CASE_SENSITIVE)
            .unwrap();
        assert_eq!(EntryId(vol.entry(d_idx).frn().0), flat_dir_id);
        assert_eq!(
            vol.find_child(d_idx, b"item_0000.txt", PATH_CASE_SENSITIVE),
            None
        );
        let first_idx = vol
            .find_child(d_idx, b"item_0010.txt", PATH_CASE_SENSITIVE)
            .unwrap();
        let last_idx = vol
            .find_child(d_idx, b"item_2499.txt", PATH_CASE_SENSITIVE)
            .unwrap();
        assert_eq!(EntryId(vol.entry(first_idx).frn().0), sample_first_id);
        assert_eq!(EntryId(vol.entry(last_idx).frn().0), sample_last_id);
        assert!(
            vol.find_child(d_idx, b"item_4999.txt", PATH_CASE_SENSITIVE)
                .is_some()
        );
        let expected = (1 + INITIAL_FILES + EXTRA_FILES - REMOVED_FILES) as u64;
        assert_eq!(vol.entry_count(), expected);
        assert!(!vol.has_orphans());
    }

    #[cfg(windows)]
    #[test]
    fn strip_verbatim_prefix_handles_disk_unc_volume_and_lone_surrogates() {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\foo")),
            PathBuf::from(r"C:\foo")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:")),
            PathBuf::from(r"C:\")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\")),
            PathBuf::from(r"C:\")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\a")),
            PathBuf::from(r"\\server\share\a")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share")),
            PathBuf::from(r"\\server\share")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\Volume{1234}\a")),
            PathBuf::from(r"\\?\Volume{1234}\a")
        );

        // 孤立 UTF-16 代理项 0xD800 经 strip_verbatim_prefix 后须按原始代码单元无损保留（不替换为 U+FFFD）。
        let mut wide: Vec<u16> = r"\\?\C:\dir\".encode_utf16().collect();
        wide.push(0xD800);
        wide.extend("x.txt".encode_utf16());
        let raw_path = PathBuf::from(OsString::from_wide(&wide));
        let stripped = strip_verbatim_prefix(&raw_path);
        let actual_wide: Vec<u16> = stripped.as_os_str().encode_wide().collect();
        let mut expected_wide: Vec<u16> = r"C:\dir\".encode_utf16().collect();
        expected_wide.push(0xD800);
        expected_wide.extend("x.txt".encode_utf16());
        assert_eq!(actual_wide, expected_wide);
        assert!(!actual_wide.contains(&0xFFFD));
    }

    #[cfg(windows)]
    #[test]
    fn normalize_roots_strips_verbatim_prefix_and_dedups() {
        let temp = TempDir::new().expect("create tempdir");
        let verbatim = PathBuf::from(format!(r"\\?\{}", temp.path().display()));
        let excludes = ExcludeMatcher::default();
        let (roots, _) =
            normalize_roots_and_hash(&[temp.path().to_path_buf(), verbatim], &excludes);
        assert_eq!(roots.len(), 1);
        assert!(!roots[0].root_path.to_string_lossy().starts_with(r"\\?\"));
        if let Some(canonical) = &roots[0].canonical_root {
            assert!(!canonical.to_string_lossy().starts_with(r"\\?\"));
        }
    }
}
