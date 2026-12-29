use crate::common::dir_utils::DirUtils;
use dashmap::DashSet;
use lru::LruCache;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tracing::warn;

/// L1 内存图标 LRU 缓存的默认字节预算上限（24 MiB）。
pub const DEFAULT_L1_MAX_BYTES: usize = 24 * 1024 * 1024;
/// L2 磁盘图标缓存的默认最大文件数量。
pub const DEFAULT_L2_MAX_FILES: usize = 4_000;
/// L2 磁盘图标缓存的默认最大总字节数（128 MiB）。
pub const DEFAULT_L2_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// 启动后按高频/最近顺序预热到 L1 内存的最大图标数量上限。
pub const MAX_PREHEAT_KEYS: usize = 100;

/// 写入 L2 时触发磁盘清理的文件数宽限阈值（超出 `l2_max_files + 256` 才扫描目录）。
const L2_CLEANUP_FILE_SLACK: usize = 256;
/// 负缓存（`failed_at`）的最大条目上限，防止长期运行下无限增长。
const FAILED_AT_MAX_ENTRIES: usize = 2_048;
/// 提取失败有效期：期间同一请求直接回退默认图标，抑制故障站点被反复抓取。
const ICON_FAILURE_TTL: Duration = Duration::from_secs(600);
/// 预热 L2 图标缓存到 L1 内存时的最大并发文件读取任务数。
const PRELOAD_CONCURRENCY: usize = 16;

/// 字节预算受限的 L1 内存图标 LRU 缓存（仅限 `IconCacheService` 内部使用）。
///
/// 失效点与触发者：
/// - 插入导致 `current_bytes > max_bytes` 时按 LRU 顺序淘汰最久未访问条目；
/// - 单条目体积超过 `max_bytes` 时直接拒绝写入，防止单张大图冲空热点缓存；
/// - `IconCacheService::remove_l1`（图标覆盖）、`clear_l1` 与 `update_cache_dir`（切换目录）主动失效。
struct L1IconCache {
    /// 按最近使用顺序维护的图标字节表（键为 `"<blake3>.webp"`）。
    entries: LruCache<String, Arc<[u8]>>,
    /// 当前驻留条目总字节数（与 `entries` 精确同步）。
    current_bytes: usize,
    /// L1 字节预算上限。
    max_bytes: usize,
}

impl L1IconCache {
    /// 创建指定字节预算上限的 L1 LRU 缓存。
    fn new(max_bytes: usize) -> Self {
        Self {
            entries: LruCache::unbounded(),
            current_bytes: 0,
            max_bytes,
        }
    }

    /// 读取并提升条目为 MRU。
    fn get(&mut self, key: &str) -> Option<Arc<[u8]>> {
        self.entries.get(key).cloned()
    }

    /// 检查键是否已驻留（不改变 LRU 顺序）。
    fn contains(&self, key: &str) -> bool {
        self.entries.contains(key)
    }

    /// 插入条目并按字节预算淘汰 LRU；单条目超出 `max_bytes` 时直接忽略。
    fn insert(&mut self, key: String, data: Arc<[u8]>) {
        let new_len = data.len();
        if new_len > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.put(key, data) {
            self.current_bytes = self.current_bytes.saturating_sub(old.len());
        }
        self.current_bytes = self.current_bytes.saturating_add(new_len);
        while self.current_bytes > self.max_bytes {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                self.current_bytes = 0;
                break;
            };
            self.current_bytes = self.current_bytes.saturating_sub(evicted.len());
        }
    }

    /// 移除指定键并扣减字节统计。
    fn remove(&mut self, key: &str) {
        if let Some(old) = self.entries.pop(key) {
            self.current_bytes = self.current_bytes.saturating_sub(old.len());
        }
    }

    /// 清空全部条目并将字节统计归零。
    fn clear(&mut self) {
        self.entries.clear();
        self.current_bytes = 0;
    }
}

/// 单飞清理标记的 RAII 复位守卫，确保任务完成、取消或 panic 时均释放清理锁。
///
/// 使用范围：仅限 `IconCacheService::cleanup_l2_if_needed`。
struct CleanupGuard<'a>(
    /// 指向所属 `IconCacheService::l2_cleanup_in_flight` 的原子单飞标记。
    &'a AtomicBool,
);

impl Drop for CleanupGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 图标缓存服务，提供有界 L1 内存 LRU 缓存（`Arc<[u8]>`）+ 有界 L2 文件缓存原语。
///
/// 失效点与触发者：
/// - **L1 内存缓存**：默认上限 24 MiB（[`DEFAULT_L1_MAX_BYTES`]）；超预算按 LRU 淘汰，单条超上限拒写，
///   图标覆盖（`remove_l1`）、显式清理（`clear_l1`）与切换目录（`update_cache_dir`）主动失效。
/// - **L2 文件缓存**：默认上限 4,000 文件 / 128 MiB（[`DEFAULT_L2_MAX_FILES`] / [`DEFAULT_L2_MAX_BYTES`]）；
///   由宿主启动后异步调用 `cleanup_l2_if_needed`，以及 `set_l2` 写入后文件数超过 `l2_max_files + 256`
///   时按修改时间从旧到新清理（单飞保护，同步移除 `cached_file_hashes`）。
/// - **负缓存 `failed_at`**：TTL 为 600 秒，硬上限 2,048 条；查询时懒清理过期条目，写入时清理过期并淘汰最旧项，
///   提取成功（`clear_failed`）或切换缓存目录（`update_cache_dir`）主动清除。
pub struct IconCacheService {
    /// L1: 字节受限 LRU 内存缓存，key 为文件名（如 "abc123.webp"），value 为共享 WebP 字节切片。
    memory_cache: Mutex<L1IconCache>,
    /// L2: 文件缓存目录路径。
    cache_dir: RwLock<String>,
    /// L2: 已缓存的文件名集合（启动时扫描填充，运行时追加，清理时同步移除）。
    cached_file_hashes: DashSet<String>,
    /// L2: 磁盘文件数量上限。
    l2_max_files: usize,
    /// L2: 磁盘文件总字节数上限。
    l2_max_bytes: u64,
    /// L2: 清理任务单飞标记（同一时刻最多一个目录扫描清理在途）。
    l2_cleanup_in_flight: AtomicBool,
    /// 提取失败时间表（键同缓存键）：仅记录网络类请求，按 TTL 自动失效且最多保留 2,048 条。
    failed_at: Mutex<HashMap<String, Instant>>,
}

impl IconCacheService {
    /// 使用默认 L1/L2 容量上限创建图标缓存服务实例。
    /// 参数：cache_dir - L2 文件缓存目录路径。
    /// 返回：初始化后的 IconCacheService（尚未扫描 L2 缓存，需调用 init()）。
    pub fn new(cache_dir: String) -> Self {
        Self::with_limits(
            cache_dir,
            DEFAULT_L1_MAX_BYTES,
            DEFAULT_L2_MAX_FILES,
            DEFAULT_L2_MAX_BYTES,
        )
    }

    /// 使用显式指定的 L1/L2 容量上限创建图标缓存服务实例。
    ///
    /// 参数：
    /// - `cache_dir` - L2 文件缓存目录路径；
    /// - `l1_max_bytes` - L1 内存 LRU 字节预算上限；
    /// - `l2_max_files` - L2 磁盘文件数量上限；
    /// - `l2_max_bytes` - L2 磁盘文件总字节数上限。
    ///
    /// 返回：初始化后的 `IconCacheService`（需再调用 `init()` 扫描已有 L2 文件）。
    pub fn with_limits(
        cache_dir: String,
        l1_max_bytes: usize,
        l2_max_files: usize,
        l2_max_bytes: u64,
    ) -> Self {
        Self {
            memory_cache: Mutex::new(L1IconCache::new(l1_max_bytes)),
            cache_dir: RwLock::new(cache_dir),
            cached_file_hashes: DashSet::new(),
            l2_max_files,
            l2_max_bytes,
            l2_cleanup_in_flight: AtomicBool::new(false),
            failed_at: Mutex::new(HashMap::new()),
        }
    }

    /// 初始化缓存服务，扫描 L2 文件缓存目录填充 `cached_file_hashes`。
    /// 参数：无。
    /// 返回：无。
    /// 特性：必须在 new()/with_limits() 之后、首次缓存操作之前调用；不直接派发后台任务，
    ///       宿主应在初始化后经自身运行时异步调用 `cleanup_l2_if_needed()`。
    pub fn init(&self) {
        let cache_dir = self.cache_dir.read().clone();
        let hashes = Self::scan_cached_icons(&cache_dir);
        for hash in hashes {
            self.cached_file_hashes.insert(hash);
        }
    }

    /// 按调用方提供的热点键顺序有界预热 L1 内存缓存（最多 `MAX_PREHEAT_KEYS` 个键且受 `l1_max_bytes` 约束）。
    ///
    /// 参数：`keys` - 按使用频次/最近访问排序的缓存键列表（如 `"abc123.webp"`）。
    /// 返回：无。
    /// 特性：跳过不存在于 L2 或已在 L1 中的条目；以有界并发（最多 16 个在途读盘）读取，
    ///       累计读取字节达到 `l1_max_bytes` 后立即停止继续派发读盘任务。
    pub async fn preheat_l1_keys(&self, keys: Vec<String>) {
        let (max_bytes, selected_keys) = {
            let l1 = self.memory_cache.lock();
            if l1.max_bytes == 0 {
                return;
            }
            let mut seen = HashSet::with_capacity(keys.len().min(MAX_PREHEAT_KEYS));
            let mut filtered = Vec::with_capacity(keys.len().min(MAX_PREHEAT_KEYS));
            for key in keys {
                if filtered.len() >= MAX_PREHEAT_KEYS {
                    break;
                }
                if key.is_empty()
                    || !key.ends_with(".webp")
                    || !self.cached_file_hashes.contains(&key)
                    || l1.contains(&key)
                {
                    continue;
                }
                if seen.insert(key.clone()) {
                    filtered.push(key);
                }
            }
            (l1.max_bytes, filtered)
        };
        if selected_keys.is_empty() {
            return;
        }

        let cache_dir = self.cache_dir.read().clone();
        let mut join_set: tokio::task::JoinSet<(String, Option<Vec<u8>>)> =
            tokio::task::JoinSet::new();
        let mut loaded_count = 0usize;
        let mut loaded_bytes = 0usize;
        let mut stopped = false;

        for key in selected_keys {
            while join_set.len() >= PRELOAD_CONCURRENCY {
                if let Some(Ok((loaded_key, Some(data)))) = join_set.join_next().await {
                    let len = data.len();
                    if len <= max_bytes {
                        self.set_l1(&loaded_key, data);
                        loaded_count += 1;
                        loaded_bytes = loaded_bytes.saturating_add(len);
                    }
                    if loaded_bytes >= max_bytes {
                        stopped = true;
                        break;
                    }
                }
            }
            if stopped || loaded_bytes >= max_bytes {
                break;
            }
            let dir = cache_dir.clone();
            join_set.spawn(async move {
                let data = tokio::fs::read(Path::new(&dir).join(&key)).await.ok();
                (key, data)
            });
        }
        while let Some(res) = join_set.join_next().await {
            if let Ok((loaded_key, Some(data))) = res {
                let len = data.len();
                if len <= max_bytes && loaded_bytes < max_bytes {
                    self.set_l1(&loaded_key, data);
                    loaded_count += 1;
                    loaded_bytes = loaded_bytes.saturating_add(len);
                }
            }
        }
        tracing::info!(
            "图标缓存热点预热完成: {} 个, {:.1} KB",
            loaded_count,
            loaded_bytes as f64 / 1024.0
        );
    }

    // ===== L1 内存缓存操作 =====

    /// 从 L1 内存缓存获取共享字节切片并刷新 LRU 热度。
    /// 参数：key - 缓存键（文件名，如 "abc123.webp"）。
    /// 返回：命中返回 `Some(Arc<[u8]>)`，未命中返回 `None`。
    pub fn get_l1(&self, key: &str) -> Option<Arc<[u8]>> {
        self.memory_cache.lock().get(key)
    }

    /// 写入 L1 内存缓存（按字节预算 LRU 淘汰；单条超过上限时拒写）。
    /// 参数：key - 缓存键；data - 图标 WebP 字节数据（接受 `Vec<u8>`、`Arc<[u8]>` 等）。
    /// 返回：无。
    pub fn set_l1(&self, key: &str, data: impl Into<Arc<[u8]>>) {
        let shared: Arc<[u8]> = data.into();
        self.memory_cache.lock().insert(key.to_string(), shared);
    }

    /// 清空 L1 内存缓存。
    /// 参数：无。
    /// 返回：无。
    pub fn clear_l1(&self) {
        self.memory_cache.lock().clear();
    }

    /// 移除 L1 内存缓存中的指定键（用于图标覆盖后强制刷新缓存）。
    /// 参数：key - 缓存键（文件名，如 "abc123.webp"）。
    /// 返回：无。
    pub fn remove_l1(&self, key: &str) {
        self.memory_cache.lock().remove(key);
    }

    /// 返回当前 L1 缓存驻留的总字节数（供监控或单元测试校验预算）。
    pub fn l1_bytes(&self) -> usize {
        self.memory_cache.lock().current_bytes
    }

    // ===== L2 文件缓存操作 =====

    /// 检查 L2 文件缓存中是否包含指定键。
    /// 参数：key - 缓存键（文件名）。
    /// 返回：存在返回 true。
    pub fn contains_l2(&self, key: &str) -> bool {
        self.cached_file_hashes.contains(key)
    }

    /// 按单飞模式扫描并清理超出 `l2_max_files` 或 `l2_max_bytes` 的最旧 `.webp` 缓存文件。
    ///
    /// 参数：无。
    /// 返回：无。
    /// 特性：目录扫描与删文件在阻塞线程池执行；删除完成后同步移除 `cached_file_hashes` 对应条目，
    ///       若扫描期间缓存目录已被切换则跳过哈希集合修改避免误删新目录索引。
    pub async fn cleanup_l2_if_needed(&self) {
        if self
            .l2_cleanup_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let _guard = CleanupGuard(&self.l2_cleanup_in_flight);
        let cache_dir = self.cache_dir.read().clone();
        let max_files = self.l2_max_files;
        let max_bytes = self.l2_max_bytes;
        let scan_dir = cache_dir.clone();

        let removed =
            tokio::task::spawn_blocking(move || trim_l2_directory(&scan_dir, max_files, max_bytes))
                .await
                .unwrap_or_default();

        if removed.is_empty() {
            return;
        }
        if *self.cache_dir.read() != cache_dir {
            return;
        }
        let removed_count = removed.len();
        for name in removed {
            self.cached_file_hashes.remove(&name);
        }
        tracing::info!("L2 图标缓存超限清理完成: 移除 {} 个旧文件", removed_count);
    }

    // ===== 负缓存（网络类提取失败）=====

    /// 记录一次提取失败（写入时清理过期项并严格限制条目数 ≤ `FAILED_AT_MAX_ENTRIES`）。
    /// 参数：key - 缓存键。返回：无。
    pub fn mark_failed(&self, key: &str) {
        let now = Instant::now();
        let mut failed = self.failed_at.lock();
        failed.retain(|_, ts| now.saturating_duration_since(*ts) < ICON_FAILURE_TTL);
        if failed.len() >= FAILED_AT_MAX_ENTRIES
            && !failed.contains_key(key)
            && let Some(oldest_key) = failed
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
        {
            failed.remove(&oldest_key);
        }
        failed.insert(key.to_string(), now);
    }

    /// 判断该键在有效期内是否已提取失败（过期条目顺手清理）。
    /// 参数：key - 缓存键。
    /// 返回：true 表示有效期内失败过，调用方应直接回退默认图标。
    pub fn is_recently_failed(&self, key: &str) -> bool {
        let mut failed = self.failed_at.lock();
        let Some(ts) = failed.get(key).copied() else {
            return false;
        };
        if ts.elapsed() < ICON_FAILURE_TTL {
            return true;
        }
        failed.remove(key);
        false
    }

    /// 清除失败记录（提取成功或手动强制刷新后调用）。
    /// 参数：key - 缓存键。返回：无。
    pub fn clear_failed(&self, key: &str) {
        self.failed_at.lock().remove(key);
    }

    /// 从 L2 文件缓存读取数据。
    /// 参数：key - 缓存键（文件名）。
    /// 返回：成功返回 Some(数据)，失败或不存在返回 None。
    pub async fn get_l2(&self, key: &str) -> Option<Vec<u8>> {
        let cache_dir = self.cache_dir.read().clone();
        let icon_path = Path::new(&cache_dir).join(key);
        tokio::fs::read(&icon_path).await.ok()
    }

    /// 异步写入 L2 文件缓存，并在文件数超过 `l2_max_files + 256` 时触发单飞清理。
    /// 参数：key - 缓存键（文件名）；data - 图标 WebP 数据。
    /// 返回：无。
    pub async fn set_l2(&self, key: &str, data: Vec<u8>) {
        let cache_dir = self.cache_dir.read().clone();
        let icon_path = Path::new(&cache_dir).join(key);
        let key_owned = key.to_string();

        if let Err(e) = tokio::fs::write(&icon_path, data).await {
            warn!("写入图标缓存失败 {:?}: {}", icon_path, e);
            return;
        }
        self.cached_file_hashes.insert(key_owned);
        if self.cached_file_hashes.len() > self.l2_max_files.saturating_add(L2_CLEANUP_FILE_SLACK) {
            self.cleanup_l2_if_needed().await;
        }
    }

    // ===== 管理操作 =====

    /// 更新图标缓存目录路径，同时清空 L1 内存缓存、负缓存并重新扫描 L2。
    /// 参数：new_cache_dir - 新的图标文件缓存目录路径。
    /// 返回：无。
    pub fn update_cache_dir(&self, new_cache_dir: &str) {
        self.memory_cache.lock().clear();

        {
            let mut cache_dir = self.cache_dir.write();
            *cache_dir = new_cache_dir.to_string();
        }

        self.cached_file_hashes.clear();
        self.failed_at.lock().clear();
        let hashes = Self::scan_cached_icons(new_cache_dir);
        for hash in hashes {
            self.cached_file_hashes.insert(hash);
        }
    }

    /// 扫描缓存目录，收集当前格式（.webp）文件名集合。
    /// 参数：cache_dir - 缓存目录路径。
    /// 返回：当前格式（.webp）文件名集合。
    fn scan_cached_icons(cache_dir: &str) -> DashSet<String> {
        let result = DashSet::new();
        match DirUtils::read_dir_or_create(cache_dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    let file_name = file_name.to_string_lossy();
                    if !file_name.ends_with(".webp") {
                        continue;
                    }
                    result.insert(file_name.into_owned());
                }
            }
            Err(e) => warn!("扫描图标缓存目录失败: {}", e),
        }
        result
    }
}

/// 扫描并按修改时间升序删除超出文件数或总字节数预算的 `.webp` 文件。
///
/// 参数：`cache_dir` - 缓存目录；`max_files` - 文件数量上限；`max_bytes` - 总字节上限。
/// 返回：已从磁盘删除的文件名列表。
fn trim_l2_directory(cache_dir: &str, max_files: usize, max_bytes: u64) -> Vec<String> {
    /// L2 磁盘清理扫描时收集的单个 `.webp` 缓存文件元数据（仅限本函数内使用）。
    struct CachedFileEntry {
        /// 缓存文件名（不含父目录，如 `"abc123.webp"`）。
        name: String,
        /// 完整磁盘路径。
        path: PathBuf,
        /// 文件字节大小。
        len: u64,
        /// 最近修改时间（用于按从旧到新排序淘汰）。
        modified: SystemTime,
    }

    let Ok(read_dir) = std::fs::read_dir(cache_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".webp") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(len);
        entries.push(CachedFileEntry {
            name,
            path: entry.path(),
            len,
            modified,
        });
    }

    let mut total_files = entries.len();
    if total_files <= max_files && total_bytes <= max_bytes {
        return Vec::new();
    }
    entries.sort_by(|a, b| {
        a.modified
            .cmp(&b.modified)
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut removed = Vec::new();
    for entry in entries {
        if total_files <= max_files && total_bytes <= max_bytes {
            break;
        }
        match std::fs::remove_file(&entry.path) {
            Ok(()) => {
                total_files = total_files.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(entry.len);
                removed.push(entry.name);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                total_files = total_files.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(entry.len);
                removed.push(entry.name);
            }
            Err(err) => {
                warn!("删除过期 L2 图标缓存失败 {:?}: {}", entry.path, err);
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证 `preheat_l1_keys` 在键数量超过并发上限（16）时能无遗漏预热至多 `MAX_PREHEAT_KEYS` 个键。
    #[tokio::test]
    async fn preheat_l1_keys_loads_bounded_top_keys() {
        let dir = tempfile::tempdir().expect("创建临时缓存目录");
        let total = MAX_PREHEAT_KEYS + 15;
        let mut keys = Vec::with_capacity(total + 1);
        for i in 0..total {
            let name = format!("icon_{i:03}.webp");
            std::fs::write(dir.path().join(&name), format!("bytes-{i}")).unwrap();
            keys.push(name);
        }
        // 非 .webp 文件应被忽略
        std::fs::write(dir.path().join("ignore.txt"), b"nope").unwrap();
        keys.push("ignore.txt".to_string());

        let service = IconCacheService::new(dir.path().to_string_lossy().into_owned());
        service.init();
        service.preheat_l1_keys(keys).await;

        for i in 0..MAX_PREHEAT_KEYS {
            let name = format!("icon_{i:03}.webp");
            assert_eq!(
                service.get_l1(&name).as_deref(),
                Some(format!("bytes-{i}").as_bytes()),
                "前 {MAX_PREHEAT_KEYS} 个热点条目 {name} 应已预热到 L1"
            );
        }
        for i in MAX_PREHEAT_KEYS..total {
            let name = format!("icon_{i:03}.webp");
            assert!(
                service.get_l1(&name).is_none(),
                "超出 MAX_PREHEAT_KEYS 的条目 {name} 不应预热"
            );
        }
        assert!(service.get_l1("ignore.txt").is_none());
    }

    /// 验证 L1 字节预算 LRU 淘汰最久未访问条目，并拒绝写入超过上限的大条目而不冲空既有缓存。
    #[test]
    fn l1_cache_evicts_lru_by_byte_budget_and_rejects_oversized_entry() {
        let dir = tempfile::tempdir().expect("创建临时缓存目录");
        let service = IconCacheService::with_limits(
            dir.path().to_string_lossy().into_owned(),
            1024,
            16,
            4096,
        );
        service.set_l1("a.webp", vec![1u8; 512]);
        service.set_l1("b.webp", vec![2u8; 512]);
        // 访问 a 使其成为 MRU，插入 c 时应淘汰 b
        assert!(service.get_l1("a.webp").is_some());
        service.set_l1("c.webp", vec![3u8; 512]);
        assert!(
            service.get_l1("b.webp").is_none(),
            "最久未访问的 b 应被淘汰"
        );
        assert!(service.get_l1("a.webp").is_some(), "最近访问的 a 应保留");
        assert!(service.get_l1("c.webp").is_some(), "新插入的 c 应保留");
        assert!(service.l1_bytes() <= 1024);

        // 超过 max_bytes 的大条目应被直接拒绝，现有条目不受影响
        service.set_l1("huge.webp", vec![9u8; 2048]);
        assert!(service.get_l1("huge.webp").is_none());
        assert!(service.get_l1("a.webp").is_some());
        assert!(service.get_l1("c.webp").is_some());
        assert!(service.l1_bytes() <= 1024);
    }

    /// 验证 L2 磁盘清理按 mtime 从旧到新删除超额文件，并同步更新 `cached_file_hashes`。
    #[tokio::test]
    async fn l2_cleanup_trims_oldest_files_over_budget() {
        let dir = tempfile::tempdir().expect("创建临时缓存目录");
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (i, name) in ["old.webp", "mid.webp", "new.webp"].iter().enumerate() {
            let path = dir.path().join(name);
            let file = std::fs::File::create(&path).expect("创建测试图标文件");
            use std::io::Write as _;
            (&file).write_all(&[i as u8; 100]).unwrap();
            file.set_modified(base + Duration::from_secs(i as u64 * 10))
                .expect("设置测试文件 mtime");
        }

        // 文件上限 2、字节上限 200：必须淘汰最旧的 old.webp
        let service =
            IconCacheService::with_limits(dir.path().to_string_lossy().into_owned(), 1024, 2, 200);
        service.init();
        assert!(service.contains_l2("old.webp"));
        service.cleanup_l2_if_needed().await;

        assert!(!dir.path().join("old.webp").exists(), "最旧文件应被删除");
        assert!(dir.path().join("mid.webp").exists());
        assert!(dir.path().join("new.webp").exists());
        assert!(!service.contains_l2("old.webp"), "哈希集合应同步移除");
        assert!(service.contains_l2("mid.webp"));
        assert!(service.contains_l2("new.webp"));

        // 进一步按字节上限（100）收紧：应再淘汰 mid.webp
        let tight =
            IconCacheService::with_limits(dir.path().to_string_lossy().into_owned(), 1024, 10, 100);
        tight.init();
        tight.cleanup_l2_if_needed().await;
        assert!(
            !dir.path().join("mid.webp").exists(),
            "超出字节预算时应删除较旧文件"
        );
        assert!(dir.path().join("new.webp").exists());
        assert!(!tight.contains_l2("mid.webp"));
        assert!(tight.contains_l2("new.webp"));
    }

    /// 验证 `failed_at` 负缓存在写入超过上限时严格控制在 `FAILED_AT_MAX_ENTRIES` 以内。
    #[test]
    fn failed_at_respects_entry_cap() {
        let dir = tempfile::tempdir().expect("创建临时缓存目录");
        let service = IconCacheService::new(dir.path().to_string_lossy().into_owned());
        for i in 0..(FAILED_AT_MAX_ENTRIES + 64) {
            service.mark_failed(&format!("k{i}.webp"));
        }
        assert!(service.failed_at.lock().len() <= FAILED_AT_MAX_ENTRIES);
        assert!(service.is_recently_failed(&format!("k{}.webp", FAILED_AT_MAX_ENTRIES + 63)));
    }
}
