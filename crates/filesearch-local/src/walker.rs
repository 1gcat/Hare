//! 基于 `crossbeam-deque` LIFO 工作窃取的无特权并行目录遍历采集器与 `BootstrapStream` 实现。
//!
//! 关键安全、性能与稳定性约束：
//! - 仅将**非排除、非符号链接/重解析点、同文件系统**的真实目录压入工作窃取栈，普通文件永不入队；
//! - 零额外 `stat` 跳过含普通文件 `CACHEDIR.TAG` 的非根目录子树（Cache Directory Tagging Standard）；
//! - Windows 下在 `std::fs::DirEntry` 存活期间直接读取 `WIN32_FIND_DATAW`（零额外系统调用），
//!   检测 `FILE_ATTRIBUTE_REPARSE_POINT`（`0x0400`）拦截符号链接与目录联接，并透传 `attributes` 支持 `attrib:`；
//! - Unix 下基于根目录 `st_dev` 强制同文件系统边界，避免误入 `/proc`、`/sys`、NFS、SSHFS、FUSE 等挂载点；
//! - [`ExcludeMatcher`] 采用精确目录名 $O(1)$ 哈希快路径 + 预折叠 `globset`（固定 `case_insensitive(false)`），
//!   避免触发 `globset` 正则退化；
//! - 缺失目录或不可读子目录优雅跳过，不阻断其余根目录建库；
//! - 冷启动期间仅维护临时的**仅目录**路径映射并在遍历结束立即释放，同时跳过 `seen_ids` 全量集合分配；
//!   对账模式通过 [`ParentChildLookupCache`] 复用既有条目的稳定 [`EntryId`]。

use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle, Scope};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, bounded};
use crossbeam_deque::{Steal, Stealer, Worker};
use filesearch_core::filetime::FILETIME_UNIX_EPOCH;
use filesearch_core::types::Frn;
use filesearch_core::{
    BootstrapBatch, BootstrapStream, CompactName, EntryId, EntryRecord, IndexStore, SourceError,
    SyncCursor, VolumeIndex, VolumeKey,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use parking_lot::{Condvar, Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::{debug, warn};

#[cfg(windows)]
use crate::id_map::fold_os_component;
use crate::id_map::{ROOT_ENTRY_ID, VolumeTracker, fold_key_component, os_str_to_compact_name};

/// 单批全量引导流产出条目上限（控制单次写锁持有时间）。
pub const DEFAULT_BOOTSTRAP_BATCH_SIZE: usize = 4096;
/// 单次对账或子树补扫期间，临时缓存含既有子项父目录的最大数量上限（按 LRU 淘汰，结束即释放归零）。
const MAX_PREEXISTING_PARENT_CACHE: usize = 64;
/// 单个有界批载荷槽位最多聚合的遍历条目数。
const WALK_BATCH_LIMIT: usize = 256;
/// 空闲工作线程等待新目录入栈或终止通知的最大单次休眠时长（消除忙等与高频轮询）。
const IDLE_WAIT_TIMEOUT: Duration = Duration::from_millis(5);
/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT` 标志位（覆盖符号链接、NTFS 目录联接与卷挂载点）。
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 单个含既有子项父目录的临时缓存槽位（携带最近访问时钟与按平台规则折叠的直接子项表）。
///
/// 仅限 `walker` 模块的 [`ParentChildLookupCache`] 内部使用。
#[derive(Debug)]
struct CachedParentChildren {
    /// 最近一次命中或构建时的访问时钟，用于 LRU 淘汰。
    last_used: u64,
    /// 该父目录既有非合成子项映射：`folded_name -> child EntryId`。
    children: FxHashMap<Box<[u8]>, EntryId>,
}

/// 单次目录对账或新建子树补扫期间的临时父目录子项 O(1) 查找缓存。
///
/// 仅在 `filesearch-local` 内部由 [`LocalBootstrapStream`]（对账模式）与 `EventTranslator`（新建子树补扫）
/// 在单次操作局部作用域内持有，操作结束即随对象析构释放（稳态内存开销为 0 字节）。
///
/// 失效点与触发者：
/// - 生命周期严格绑定于单次对账流或单次 `walk_created_subtree` 调用，调用结束即整体失效释放；
/// - 协调线程为单写者，操作期间无外部并发写入；当活跃含既有子项父目录数超过
///   [`MAX_PREEXISTING_PARENT_CACHE`] 时，按最近访问时钟自动淘汰最久未用父目录。
#[derive(Debug, Default)]
pub(crate) struct ParentChildLookupCache {
    /// 首次访问时在 `VolumeIndex` 中无任何非合成既有子项的目录集合（命中即可 O(1) 判定无既有子项）。
    fresh_empty_dirs: FxHashSet<EntryId>,
    /// 含既有子项的活跃父目录有界 LRU 缓存：`parent_id -> CachedParentChildren`。
    preexisting_parents: FxHashMap<EntryId, CachedParentChildren>,
    /// 单调递增访问时钟，用于缓存满时定位最久未用父目录。
    tick: u64,
    /// 仅限测试统计：实际扫描 `VolumeIndex::children` 构建父目录子表的次数。
    #[cfg(test)]
    children_scan_count: u64,
}

impl ParentChildLookupCache {
    /// 创建空的单次遍历父目录子项查找缓存。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 将本次遍历中新创建的空目录标记为无既有子项，使该目录下全部后续文件均 O(1) 跳过索引查找。
    ///
    /// 入参：`dir_id` 为新分配的目录合成标识。
    pub(crate) fn mark_fresh_empty(&mut self, dir_id: EntryId) {
        self.fresh_empty_dirs.insert(dir_id);
    }

    /// 在 `vol` 中按当前平台文件名规则 O(1) 查找 `parent_id` 下的既有非合成子项 [`EntryId`]。
    ///
    /// - 若 `parent_id` 在首次触达时没有任何既有子项，将其记录至 `fresh_empty_dirs`，后续全量零分配 O(1) 返回 `None`；
    /// - 若 `parent_id` 含既有子项，仅扫描其直接子链一次并构建有界 LRU 子表（Windows 按保留重音的 `fold_exact`、
    ///   Unix 按原始字节），彻底避免扁平大目录插入/对账退化为 $O(N^2)$。
    ///
    /// 入参：`vol` 为当前卷索引只读视图，`parent_id` 为父目录合成标识，`raw_name` 为待查子项原始字节。
    /// 返回：命中既有非合成子项时返回 `Some(EntryId)`，否则返回 `None`。
    pub(crate) fn lookup_existing(
        &mut self,
        vol: &VolumeIndex,
        parent_id: EntryId,
        raw_name: &[u8],
    ) -> Option<EntryId> {
        if raw_name.is_empty() || self.fresh_empty_dirs.contains(&parent_id) {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        let now_tick = self.tick;
        let folded = fold_key_component(raw_name);

        if let Some(cached) = self.preexisting_parents.get_mut(&parent_id) {
            cached.last_used = now_tick;
            return cached.children.get(folded.as_ref()).copied();
        }

        let Some(parent_idx) = vol.head_of(Frn(parent_id.0)) else {
            self.fresh_empty_dirs.insert(parent_id);
            return None;
        };
        let mut iter = vol.children(parent_idx).filter(|&c| !vol.is_synthetic(c));
        let Some(first_child) = iter.next() else {
            self.fresh_empty_dirs.insert(parent_id);
            return None;
        };

        #[cfg(test)]
        {
            self.children_scan_count += 1;
        }

        let mut children_map: FxHashMap<Box<[u8]>, EntryId> = FxHashMap::default();
        let insert_child = |map: &mut FxHashMap<Box<[u8]>, EntryId>, child_idx: u32| {
            let view = vol.entry(child_idx);
            let raw = view.name();
            if !raw.is_empty() {
                map.entry(fold_key_component(raw))
                    .or_insert(EntryId(view.frn().0));
            }
        };
        insert_child(&mut children_map, first_child);
        for child_idx in iter {
            insert_child(&mut children_map, child_idx);
        }

        let found = children_map.get(folded.as_ref()).copied();
        if self.preexisting_parents.len() >= MAX_PREEXISTING_PARENT_CACHE
            && let Some(&evict_key) = self
                .preexisting_parents
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k)
        {
            self.preexisting_parents.remove(&evict_key);
        }
        self.preexisting_parents.insert(
            parent_id,
            CachedParentChildren {
                last_used: now_tick,
                children: children_map,
            },
        );
        found
    }

    /// 仅限测试：返回本次操作期间扫描 `VolumeIndex::children` 的总次数。
    #[cfg(test)]
    pub(crate) fn children_scan_count(&self) -> u64 {
        self.children_scan_count
    }
}

/// 从目录项元数据提取的跨平台归一化属性集合。
///
/// 仅限 `filesearch-local` 内部由 `walker` 与 `watcher` 共享。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExtractedMeta {
    /// 是否为真实目录（不含符号链接、Windows 目录联接与卷挂载点）。
    pub(crate) is_dir: bool,
    /// 文件逻辑大小（字节）；目录、符号链接或重解析点为 `None`。
    pub(crate) size: Option<u64>,
    /// 最近修改时间（Windows FILETIME 100 ns 刻）；读取失败时为 `None`。
    pub(crate) modified_ft: Option<i64>,
    /// Win32 `FILE_ATTRIBUTE_*` 位掩码（Windows 由 `WIN32_FIND_DATAW` 或元数据提供；Unix 为 `None`）。
    pub(crate) attributes: Option<u32>,
}

/// 从已获取的 `std::fs::Metadata` 与 `fs::FileType` 提取跨平台统一条目元数据。
///
/// Windows 上自动检测 `FILE_ATTRIBUTE_REPARSE_POINT`（`0x0400`）拦截符号链接/目录联接/挂载点，
/// 并透传 `attributes`；Unix 上保留 `attributes = None`。
pub(crate) fn extract_entry_meta(meta: &fs::Metadata, file_type: fs::FileType) -> ExtractedMeta {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let attrs = meta.file_attributes();
        let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
        let is_symlink = file_type.is_symlink() || is_reparse;
        let is_dir = file_type.is_dir() && !is_symlink;
        ExtractedMeta {
            is_dir,
            size: (!is_dir && !is_symlink).then_some(meta.len()),
            modified_ft: meta.modified().ok().map(system_time_to_filetime),
            attributes: Some(attrs),
        }
    }
    #[cfg(not(windows))]
    {
        let is_symlink = file_type.is_symlink();
        let is_dir = file_type.is_dir() && !is_symlink;
        ExtractedMeta {
            is_dir,
            size: (!is_dir && !is_symlink).then_some(meta.len()),
            modified_ft: meta.modified().ok().map(system_time_to_filetime),
            attributes: None,
        }
    }
}

/// 单条无锁目录遍历产出记录（工作线程现场完成元数据提取，消费线程零系统调用）。
///
/// 仅限 `filesearch-local` 内部由 [`LocalBootstrapStream`] 与 `watcher::EventTranslator` 消费。
pub(crate) struct WalkedRawEntry {
    /// 相对于遍历根（或子树补扫所属监控根）的路径组件字节（非空）。
    pub(crate) rel_components: Vec<CompactName>,
    /// 是否为真实目录（不含符号链接、Windows 目录联接与卷挂载点）。
    pub(crate) is_dir: bool,
    /// 文件逻辑大小（字节）；目录、符号链接或读取失败时为 `None`。
    pub(crate) size: Option<u64>,
    /// 最近修改时间（Windows FILETIME 100 ns 刻）；读取失败时为 `None`。
    pub(crate) modified_ft: Option<i64>,
    /// Win32 `FILE_ATTRIBUTE_*` 位掩码（Windows 上由 `WIN32_FIND_DATAW` 免费获得；Unix 为 `None`）。
    pub(crate) attributes: Option<u32>,
}

/// 仅限目录入栈的 LIFO 工作窃取作业单元。
struct DirJob {
    /// 待读取目录的绝对路径。
    abs_path: PathBuf,
    /// 该目录相对于所属根的组件前缀（根目录为空切片）。
    rel_prefix: Arc<[CompactName]>,
}

/// 单个有界批载荷槽位：工作线程在发送首条记录后立即移交句柄，并在消费端取走前继续原位追加。
type WalkBatch = Arc<Mutex<Option<Vec<WalkedRawEntry>>>>;

/// 零首条延迟的有界批发送器（借鉴 `fd` 的批通道设计）。
///
/// 推入第 1 条记录时立即投递至有界通道（消除首包延迟）；在消费端取走前继续向同一 `Vec` 原位追加，
/// 到达 [`WALK_BATCH_LIMIT`] 或通道背压后切换新批，接收端断开（早停 `Drop`）时立即返回 `false`。
struct BatchSender {
    /// 当前可原位追加的在途批；为 `None` 表示尚未创建或已被取走/写满。
    current: Option<WalkBatch>,
    /// 有界通道发送端。
    tx: Sender<WalkBatch>,
}

impl BatchSender {
    /// 构造绑定到有界通道发送端的批发送器。
    fn new(tx: Sender<WalkBatch>) -> Self {
        Self { current: None, tx }
    }

    /// 推入单条遍历记录；接收端已关闭时返回 `false` 以驱动工作线程尽快退出。
    fn send(&mut self, entry: WalkedRawEntry) -> bool {
        if let Some(batch) = &self.current
            && let Some(mut guard) = batch.try_lock()
            && let Some(vec) = guard.as_mut()
            && vec.len() < WALK_BATCH_LIMIT
        {
            vec.push(entry);
            return true;
        }
        let mut vec = Vec::with_capacity(WALK_BATCH_LIMIT.min(64));
        vec.push(entry);
        let batch = Arc::new(Mutex::new(Some(vec)));
        if self.tx.send(Arc::clone(&batch)).is_err() {
            self.current = None;
            return false;
        }
        self.current = Some(batch);
        true
    }
}

/// 并行目录遍历器工作线程空闲与终止同步状态。
struct IdleState {
    /// 当前已入栈或正在扫描中的在途目录作业总数（归零即全部完成）。
    in_flight: usize,
    /// 当前在条件变量上等待新目录入栈的工作线程数。
    waiting_workers: usize,
    /// 全部完成或收到中止信号时置 `true`。
    done: bool,
}

impl IdleState {
    /// 构造初始空闲同步状态。
    fn new() -> Self {
        Self {
            in_flight: 0,
            waiting_workers: 0,
            done: false,
        }
    }
}

/// 多工作线程共享的只读配置、取消令牌与空闲唤醒原语。
struct WalkSharedContext {
    /// 排除规则匹配器。
    excludes: ExcludeMatcher,
    /// 调用方（如引擎关闭）的外部取消令牌，本遍历器只读绝不改写。
    external_stop: Arc<AtomicBool>,
    /// 本次遍历专属的局部取消令牌（早停 `Drop` 或通道断开时置位）。
    local_stop: Arc<AtomicBool>,
    /// 条件变量空闲同步原语。
    idle: Arc<(Mutex<IdleState>, Condvar)>,
    /// Unix 根目录设备号 `st_dev`（读取失败或非 Unix 为 `None`）。
    // 仅在 Unix 平台的挂载点边界判断中读取；Windows 保留字段以保持构造签名一致。
    #[cfg_attr(not(unix), allow(dead_code))]
    root_dev: Option<u64>,
}

impl WalkSharedContext {
    /// 判断外部或本地取消令牌是否已触发。
    #[inline]
    fn is_stopped(&self) -> bool {
        self.local_stop.load(Ordering::Acquire) || self.external_stop.load(Ordering::Acquire)
    }

    /// 置位本地中止标记并唤醒所有正在等待的工作线程立即退出。
    fn signal_done(&self) {
        self.local_stop.store(true, Ordering::Release);
        let (lock, cvar) = &*self.idle;
        lock.lock().done = true;
        cvar.notify_all();
    }
}

/// 判断 Unix 子目录设备号是否与扫描根目录处于同一文件系统（避免误入 `/proc`、`/sys`、NFS、FUSE 等挂载点）。
///
/// 入参：`root_dev` 为遍历根设备号（无法获取时为 `None`），`child_dev` 为候选子目录设备号。
/// 返回：仅当 `root_dev` 为 `None` 或等于 `child_dev` 时返回 `true`。
#[cfg(any(unix, test))]
#[inline]
pub(crate) fn should_descend_unix_dev(root_dev: Option<u64>, child_dev: u64) -> bool {
    root_dev.is_none_or(|rd| rd == child_dev)
}

/// 排除规则双层匹配器：精确目录名 $O(1)$ 哈希快路径 + 预折叠 `globset` 路径/文件名通配集合。
///
/// 编译期始终固定 `GlobBuilder::case_insensitive(false)`（避免 `globset` 全部 6 条 $O(1)$/SIMD
/// 快路径退化为正则）；Windows 下在编译与匹配两侧统一执行与 [`fold_key_component`] 一致的折叠。
#[derive(Debug, Clone, Default)]
pub struct ExcludeMatcher {
    /// 纯精确目录名快路径（无 `/`、`\` 与 glob 元字符 `*?[{`）：O(1) 哈希查找，仅匹配目录。
    exact_dir_names: FxHashSet<Box<[u8]>>,
    /// 通用 glob 规则集合（覆盖路径规则如 `build/cache`、`**/dist` 及单段通配如 `*.tmp`）。
    glob_set: Option<Arc<GlobSet>>,
    /// 规范化后的有效规则字节（仅用于 `sorted_keys()` 确定性配置指纹计算）。
    normalized_rules: Vec<Vec<u8>>,
}

/// 将 glob 模式中的字面量字符按当前平台折叠规则预处理（保留通配元字符结构）。
///
/// 仅在 Windows 上按 glob 语法分隔符切分字面片段并调用 [`fold_key_component`]，
/// 非 Windows 平台原样返回以保留大小写敏感语义。
fn fold_glob_pattern(pattern: &str) -> String {
    #[cfg(not(windows))]
    {
        pattern.to_string()
    }
    #[cfg(windows)]
    {
        let mut out = String::with_capacity(pattern.len());
        let mut run_start = 0;
        for (idx, ch) in pattern.char_indices() {
            if matches!(
                ch,
                '*' | '?' | '[' | ']' | '{' | '}' | ',' | '!' | '-' | '/'
            ) {
                if run_start < idx {
                    let folded = fold_key_component(&pattern.as_bytes()[run_start..idx]);
                    out.push_str(&String::from_utf8_lossy(&folded));
                }
                out.push(ch);
                run_start = idx + ch.len_utf8();
            }
        }
        if run_start < pattern.len() {
            let folded = fold_key_component(&pattern.as_bytes()[run_start..]);
            out.push_str(&String::from_utf8_lossy(&folded));
        }
        out
    }
}

/// 将相对路径各段字节以 `/` 拼接，并在 Windows 上执行与 [`fold_key_component`] 一致的折叠。
fn join_folded_rel_path<'a>(parts: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, raw) in parts.enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        #[cfg(windows)]
        {
            out.extend_from_slice(&fold_key_component(raw));
        }
        #[cfg(not(windows))]
        {
            out.extend_from_slice(raw);
        }
    }
    out
}

/// 在已折叠且以 `/` 分隔的相对路径字节切片上匹配 `glob_set`（按需逐级检测祖先目录前缀）。
fn matches_glob_with_prefixes(glob_set: &GlobSet, joined: &[u8], check_prefixes: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if check_prefixes {
            for (idx, &b) in joined.iter().enumerate() {
                if b == b'/' && glob_set.is_match(Path::new(OsStr::from_bytes(&joined[..idx]))) {
                    return true;
                }
            }
        }
        glob_set.is_match(Path::new(OsStr::from_bytes(joined)))
    }
    #[cfg(not(unix))]
    {
        let text = String::from_utf8_lossy(joined);
        if check_prefixes {
            for (idx, b) in text.bytes().enumerate() {
                if b == b'/' && glob_set.is_match(&text[..idx]) {
                    return true;
                }
            }
        }
        glob_set.is_match(text.as_ref())
    }
}

impl ExcludeMatcher {
    /// 基于配置字符串切片构建排除规则匹配器（支持精确目录名与 glob 通配模式）。
    ///
    /// - `excludes`：配置中的排除项列表（如 `[".git", "*.tmp", "build/cache", "**/dist"]`）。
    /// - 单条非法 glob 模式仅记录 `warn!` 日志并跳过，不影响其余有效规则。
    pub fn new(excludes: &[String]) -> Self {
        let mut exact_dir_names = FxHashSet::default();
        let mut glob_builder = GlobSetBuilder::new();
        let mut has_glob = false;
        let mut normalized_rules = Vec::new();

        for raw in excludes {
            let normalized = raw.trim().replace('\\', "/");
            let trimmed = normalized.trim_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            let is_exact_dir = !trimmed.contains('/') && !trimmed.contains(['*', '?', '[', '{']);
            if is_exact_dir {
                let folded = fold_key_component(trimmed.as_bytes());
                exact_dir_names.insert(folded.clone());
                normalized_rules.push(folded.into_vec());
                continue;
            }

            let folded_pat = fold_glob_pattern(trimmed);
            let primary = match GlobBuilder::new(&folded_pat)
                .case_insensitive(false)
                .literal_separator(true)
                .build()
            {
                Ok(g) => g,
                Err(err) => {
                    warn!(pattern = %trimmed, error = %err, "ignoring invalid fallback exclude glob pattern");
                    continue;
                }
            };
            glob_builder.add(primary);
            has_glob = true;
            normalized_rules.push(folded_pat.as_bytes().to_vec());

            // 单段 glob（如 `*.tmp`、`cache-*`）同时编译 `**/<pattern>` 以覆盖根目录与任意嵌套层级。
            if !folded_pat.contains('/') {
                let nested_pat = format!("**/{folded_pat}");
                if let Ok(nested_glob) = GlobBuilder::new(&nested_pat)
                    .case_insensitive(false)
                    .literal_separator(true)
                    .build()
                {
                    glob_builder.add(nested_glob);
                }
            }
        }

        let glob_set = if has_glob {
            match glob_builder.build() {
                Ok(set) => Some(Arc::new(set)),
                Err(err) => {
                    warn!(error = %err, "failed to build fallback exclude glob set");
                    None
                }
            }
        } else {
            None
        };

        Self {
            exact_dir_names,
            glob_set,
            normalized_rules,
        }
    }

    /// 判断以 `OsStr` 切片表示的相对路径是否命中排除规则（供 `notify` 监听事件与调用方统一复用）。
    ///
    /// - `components`：相对于根目录的路径组件切片（不含根目录自身）；
    /// - `target_is_dir`：目标条目自身是否为目录；精确目录名规则在为 `false` 时仅检查父祖先目录，
    ///   glob 规则同时检查祖先目录前缀与完整相对路径。
    pub fn is_excluded_rel_components(&self, components: &[&OsStr], target_is_dir: bool) -> bool {
        if (self.exact_dir_names.is_empty() && self.glob_set.is_none()) || components.is_empty() {
            return false;
        }
        let compact: Vec<CompactName> = components
            .iter()
            .map(|c| os_str_to_compact_name(c))
            .collect();
        self.is_excluded_compact(&compact, target_is_dir)
    }

    /// 判断以 [`CompactName`] 切片表示的相对路径是否命中排除规则。
    ///
    /// - `components`：相对于根目录的路径组件切片（不含根目录自身）；
    /// - `target_is_dir`：目标条目自身是否为目录。
    pub fn is_excluded_compact(&self, components: &[CompactName], target_is_dir: bool) -> bool {
        if (self.exact_dir_names.is_empty() && self.glob_set.is_none()) || components.is_empty() {
            return false;
        }
        if !self.exact_dir_names.is_empty() {
            let check_len = if target_is_dir {
                components.len()
            } else {
                components.len().saturating_sub(1)
            };
            if components[..check_len].iter().any(|c| {
                self.exact_dir_names
                    .contains(fold_key_component(c.as_bytes()).as_ref())
            }) {
                return true;
            }
        }
        if let Some(glob_set) = &self.glob_set {
            let joined = join_folded_rel_path(components.iter().map(CompactName::as_bytes));
            return matches_glob_with_prefixes(glob_set, &joined, true);
        }
        false
    }

    /// 判断已通过排除检查的父目录下单个子项是否命中排除规则（避免为剪枝条目克隆路径前缀）。
    ///
    /// 入参：`parent_prefix` 为已放行的父目录组件切片，`child_name` 为子项名，`child_is_dir` 表示是否为真实目录。
    fn is_excluded_child(
        &self,
        parent_prefix: &[CompactName],
        child_name: &CompactName,
        child_is_dir: bool,
    ) -> bool {
        if self.exact_dir_names.is_empty() && self.glob_set.is_none() {
            return false;
        }
        if child_is_dir
            && !self.exact_dir_names.is_empty()
            && self
                .exact_dir_names
                .contains(fold_key_component(child_name.as_bytes()).as_ref())
        {
            return true;
        }
        if let Some(glob_set) = &self.glob_set {
            let joined = join_folded_rel_path(
                parent_prefix
                    .iter()
                    .map(CompactName::as_bytes)
                    .chain(std::iter::once(child_name.as_bytes())),
            );
            return matches_glob_with_prefixes(glob_set, &joined, false);
        }
        false
    }

    /// 返回按稳定字节序排列且去重后的规范化排除键（供计算确定性配置哈希使用）。
    pub fn sorted_keys(&self) -> Vec<Vec<u8>> {
        let mut keys = self.normalized_rules.clone();
        keys.sort_unstable();
        keys.dedup();
        keys
    }
}

/// 将标准库 [`SystemTime`] 转换为 Windows FILETIME（1601-01-01 起算 100ns tick）。
///
/// 全域不 panic，极端越界值饱和处理。
pub fn system_time_to_filetime(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => {
            let ticks = i64::try_from(since.as_nanos() / 100).unwrap_or(i64::MAX);
            FILETIME_UNIX_EPOCH.saturating_add(ticks)
        }
        Err(before) => {
            let ticks = i64::try_from(before.duration().as_nanos() / 100).unwrap_or(i64::MAX);
            FILETIME_UNIX_EPOCH.saturating_sub(ticks)
        }
    }
}

/// 从相对根目录的路径中提取普通路径组件切片（过滤 `.` 等非正常组件）。
pub(crate) fn relative_normal_components(rel: &Path) -> Vec<&OsStr> {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect()
}

/// 将绝对路径剥离根目录（或其 `canonicalize` 真实路径 / Windows 忽略大小写前缀）并返回相对组件列表。
pub(crate) fn strip_relative_components<'a>(
    root: &Path,
    canonical_root: Option<&Path>,
    path: &'a Path,
) -> Option<Vec<&'a OsStr>> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(relative_normal_components(rel));
    }
    if let Some(canon) = canonical_root
        && let Ok(rel) = path.strip_prefix(canon)
    {
        return Some(relative_normal_components(rel));
    }
    // Windows 大小写不敏感路径兜底比对：按组件逐段做忽略大小写比较。
    #[cfg(windows)]
    {
        let root_comps: Vec<_> = root.components().collect();
        let path_comps: Vec<_> = path.components().collect();
        if path_comps.len() >= root_comps.len() {
            let prefix_matches = root_comps.iter().zip(&path_comps).all(|(rc, pc)| {
                fold_os_component(rc.as_os_str()) == fold_os_component(pc.as_os_str())
            });
            if prefix_matches {
                let rel_parts = path_comps[root_comps.len()..]
                    .iter()
                    .filter_map(|c| match c {
                        Component::Normal(part) => Some(*part),
                        _ => None,
                    })
                    .collect();
                return Some(rel_parts);
            }
        }
    }
    None
}

/// 将单条 [`WalkedRawEntry`] 转化为一个或多个 [`EntryRecord`]（含按需补齐的中间祖先目录）。
///
/// - 仅将目录条目写入临时 `dir_ids` 映射，文件条目永不进入 `dir_ids`；
/// - 对账模式（`existing == Some((vol, lookup_cache))`）经 [`ParentChildLookupCache`] 以 $O(1)$ 复用既有 `EntryId`，
///   既保证跨对账条目 ID 稳定，又避免扁平大目录插入时退化为 $O(N^2)$；
/// - 直接使用工作线程预采集的 `rel_components`、`size`、`modified_ft` 与 `attributes`，消费端零系统调用。
fn append_walked_entry_records(
    entry: &WalkedRawEntry,
    mut existing: Option<(&VolumeIndex, &mut ParentChildLookupCache)>,
    dir_ids: &mut FxHashMap<(EntryId, Box<[u8]>), EntryId>,
    tracker: &mut VolumeTracker,
    mut seen_ids: Option<&mut FxHashSet<EntryId>>,
    out: &mut Vec<EntryRecord>,
) {
    if entry.rel_components.is_empty() {
        return;
    }
    let last_idx = entry.rel_components.len() - 1;
    let mut parent_id = ROOT_ENTRY_ID;

    // 1. 解析或补建所有中间祖先目录（仅目录进入 `dir_ids` 临时映射）。
    for comp in &entry.rel_components[..last_idx] {
        if comp.as_bytes().is_empty() {
            return;
        }
        let key = (parent_id, fold_key_component(comp.as_bytes()));
        if let Some(&cached_id) = dir_ids.get(&key) {
            if let Some(seen) = seen_ids.as_deref_mut() {
                seen.insert(cached_id);
            }
            parent_id = cached_id;
            continue;
        }

        if let Some(existing_id) = existing
            .as_mut()
            .and_then(|(vol, cache)| cache.lookup_existing(vol, parent_id, comp.as_bytes()))
        {
            dir_ids.insert(key, existing_id);
            if let Some(seen) = seen_ids.as_deref_mut() {
                seen.insert(existing_id);
            }
            parent_id = existing_id;
        } else {
            let anc_id = tracker.alloc_id();
            dir_ids.insert(key, anc_id);
            if let Some((_, cache)) = existing.as_mut() {
                cache.mark_fresh_empty(anc_id);
            }
            if let Some(seen) = seen_ids.as_deref_mut() {
                seen.insert(anc_id);
            }
            out.push(EntryRecord {
                entry_id: anc_id,
                parent_id,
                name: comp.clone(),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            });
            parent_id = anc_id;
        }
    }

    // 2. 解析/分配叶子条目；仅当叶子是目录时才缓存到 `dir_ids`。
    let leaf_name = &entry.rel_components[last_idx];
    if leaf_name.as_bytes().is_empty() {
        return;
    }

    let entry_id = if entry.is_dir {
        let key = (parent_id, fold_key_component(leaf_name.as_bytes()));
        if let Some(&cached_id) = dir_ids.get(&key) {
            cached_id
        } else if let Some(existing_id) = existing
            .as_mut()
            .and_then(|(vol, cache)| cache.lookup_existing(vol, parent_id, leaf_name.as_bytes()))
        {
            dir_ids.insert(key, existing_id);
            existing_id
        } else {
            let new_id = tracker.alloc_id();
            dir_ids.insert(key, new_id);
            if let Some((_, cache)) = existing.as_mut() {
                cache.mark_fresh_empty(new_id);
            }
            new_id
        }
    } else {
        existing
            .as_mut()
            .and_then(|(vol, cache)| cache.lookup_existing(vol, parent_id, leaf_name.as_bytes()))
            .unwrap_or_else(|| tracker.alloc_id())
    };

    if entry.is_dir {
        tracker.take_unwalked(entry_id);
    }
    if let Some(seen) = seen_ids {
        seen.insert(entry_id);
    }
    out.push(EntryRecord {
        entry_id,
        parent_id,
        name: leaf_name.clone(),
        is_dir: entry.is_dir,
        size: entry.size,
        modified_ft: entry.modified_ft,
        attributes: entry.attributes,
    });
}

/// 判断路径是否指向真实存在的目录（允许根路径本身解析到目录）。
pub(crate) fn is_existing_dir(root: &Path) -> bool {
    fs::metadata(root).is_ok_and(|m| m.is_dir())
}

/// 读取 Unix 路径所在文件系统设备号 `st_dev`（非 Unix 或读取失败返回 `None`）。
fn read_unix_root_dev(root: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(root).ok().map(|m| m.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        None
    }
}

/// 计算本地目录遍历器专用有界线程池的线程数（限制在 `2..=4`，避免磁盘 I/O 争抢全局 Rayon 查询排序池）。
fn walker_pool_threads() -> usize {
    thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(2)
        .clamp(2, 4)
}

/// 从本地 LIFO 栈或其它工作线程窃取下一个待扫描目录作业。
fn find_dir_job(
    worker_idx: usize,
    local: &Worker<DirJob>,
    stealers: &[Stealer<DirJob>],
    ctx: &WalkSharedContext,
) -> Option<DirJob> {
    if let Some(job) = local.pop() {
        return Some(job);
    }
    loop {
        if ctx.is_stopped() {
            return None;
        }
        let mut retry = false;
        for (i, stealer) in stealers.iter().enumerate() {
            if i == worker_idx {
                continue;
            }
            match stealer.steal_batch_and_pop(local) {
                Steal::Success(job) => return Some(job),
                Steal::Retry => retry = true,
                Steal::Empty => {}
            }
        }
        if !retry {
            return None;
        }
    }
}

/// 读取单个目录、执行零额外 `stat` 的 `CACHEDIR.TAG` 剪枝、过滤排除规则并采集跨平台元数据。
///
/// 返回：`false` 表示通道已断开或收到取消信号，工作线程应立即退出。
fn scan_directory(
    job: DirJob,
    ctx: &WalkSharedContext,
    batch_sender: &mut BatchSender,
    child_jobs: &mut Vec<DirJob>,
) -> bool {
    if ctx.is_stopped() {
        return false;
    }
    let read_dir = match fs::read_dir(&job.abs_path) {
        Ok(rd) => rd,
        Err(err) => {
            debug!(path = %job.abs_path.display(), error = %err, "skipping unreadable directory during local walk");
            return true;
        }
    };

    let mut raw_entries = Vec::new();
    let mut has_cachedir_tag = false;
    let check_cachedir_tag = !job.rel_prefix.is_empty();

    for entry_res in read_dir {
        if ctx.is_stopped() {
            return false;
        }
        let dir_entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                debug!(path = %job.abs_path.display(), error = %err, "skipping unreadable directory entry during local walk");
                continue;
            }
        };
        let file_type = match dir_entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                debug!(path = %dir_entry.path().display(), error = %err, "skipping entry without file type during local walk");
                continue;
            }
        };
        let file_name = dir_entry.file_name();
        if check_cachedir_tag
            && !file_type.is_dir()
            && !file_type.is_symlink()
            && file_name == OsStr::new("CACHEDIR.TAG")
        {
            has_cachedir_tag = true;
            break;
        }
        raw_entries.push((dir_entry, file_name, file_type));
    }

    if has_cachedir_tag {
        debug!(path = %job.abs_path.display(), "pruning CACHEDIR.TAG directory during local walk");
        return true;
    }

    for (dir_entry, file_name, file_type) in raw_entries {
        if ctx.is_stopped() {
            return false;
        }
        let compact_name = os_str_to_compact_name(&file_name);
        if compact_name.as_bytes().is_empty() {
            continue;
        }
        let rough_is_dir = file_type.is_dir() && !file_type.is_symlink();
        if ctx
            .excludes
            .is_excluded_child(&job.rel_prefix, &compact_name, rough_is_dir)
        {
            continue;
        }

        // Windows 直接读取 live `std::fs::DirEntry::metadata()`（WIN32_FIND_DATAW，零额外 syscall）；
        // Unix 单次 `lstat` 同时获取大小、修改时间与设备号 `st_dev`。
        #[cfg(windows)]
        let meta = match dir_entry.metadata() {
            Ok(m) => m,
            Err(err) => {
                debug!(path = %job.abs_path.join(&file_name).display(), error = %err, "skipping unreadable Windows entry metadata");
                continue;
            }
        };
        #[cfg(unix)]
        let meta = {
            use std::os::unix::fs::MetadataExt;
            let _ = dir_entry;
            let child_path = job.abs_path.join(&file_name);
            let m = match fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(err) => {
                    debug!(path = %child_path.display(), error = %err, "skipping unreadable Unix entry metadata");
                    continue;
                }
            };
            if rough_is_dir && !should_descend_unix_dev(ctx.root_dev, m.dev()) {
                debug!(
                    path = %child_path.display(),
                    root_dev = ?ctx.root_dev,
                    child_dev = m.dev(),
                    "skipping cross-filesystem mount point during local walk"
                );
                continue;
            }
            m
        };
        #[cfg(not(any(windows, unix)))]
        let meta = {
            let _ = dir_entry;
            let child_path = job.abs_path.join(&file_name);
            match fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(err) => {
                    debug!(path = %child_path.display(), error = %err, "skipping unreadable entry metadata");
                    continue;
                }
            }
        };

        let extracted = extract_entry_meta(&meta, file_type);
        let mut rel_components = Vec::with_capacity(job.rel_prefix.len() + 1);
        rel_components.extend_from_slice(&job.rel_prefix);
        rel_components.push(compact_name);

        let extracted = if extracted.is_dir {
            let child_path = job.abs_path.join(&file_name);
            // Windows NTFS 父目录 `$INDEX_ALLOCATION` 中子目录的 `ftLastWriteTime` 会延迟同步，
            // 仅对真实子目录（约占条目 10%，且本就需打开枚举）补一次 `symlink_metadata` 读取最新
            // `$STANDARD_INFORMATION` 时间戳，避免冷启动后的无变更对账误报全部目录已变化；
            // 普通文件（90%+）全程保持 `WIN32_FIND_DATAW` 零额外系统调用。
            #[cfg(windows)]
            let refreshed = fs::symlink_metadata(&child_path)
                .ok()
                .map(|dir_meta| extract_entry_meta(&dir_meta, dir_meta.file_type()))
                .unwrap_or(extracted);
            #[cfg(not(windows))]
            let refreshed = extracted;
            if refreshed.is_dir {
                child_jobs.push(DirJob {
                    abs_path: child_path,
                    rel_prefix: Arc::from(rel_components.as_slice()),
                });
            }
            refreshed
        } else {
            extracted
        };

        if !batch_sender.send(WalkedRawEntry {
            rel_components,
            is_dir: extracted.is_dir,
            size: extracted.size,
            modified_ft: extracted.modified_ft,
            attributes: extracted.attributes,
        }) {
            return false;
        }
    }

    true
}

/// 单个 LIFO 工作窃取线程主循环。
fn worker_loop(
    worker_idx: usize,
    local: Worker<DirJob>,
    stealers: &[Stealer<DirJob>],
    ctx: &WalkSharedContext,
    tx: Sender<WalkBatch>,
) {
    let mut batch_sender = BatchSender::new(tx);
    let mut child_jobs = Vec::new();

    loop {
        if ctx.is_stopped() {
            ctx.signal_done();
            break;
        }

        let Some(job) = find_dir_job(worker_idx, &local, stealers, ctx) else {
            let (lock, cvar) = &*ctx.idle;
            let mut state = lock.lock();
            if state.done || state.in_flight == 0 || ctx.is_stopped() {
                state.done = true;
                cvar.notify_all();
                break;
            }
            state.waiting_workers += 1;
            let _ = cvar.wait_for(&mut state, IDLE_WAIT_TIMEOUT);
            state.waiting_workers -= 1;
            continue;
        };

        child_jobs.clear();
        if !scan_directory(job, ctx, &mut batch_sender, &mut child_jobs) {
            ctx.signal_done();
            break;
        }

        // 先增加在途子目录计数再压栈，避免其它线程在压栈间隙误判 `in_flight == 0` 提前退出。
        let added = child_jobs.len();
        if added > 0 {
            let (lock, _) = &*ctx.idle;
            lock.lock().in_flight += added;
            for child in child_jobs.drain(..) {
                local.push(child);
            }
        }

        let (lock, cvar) = &*ctx.idle;
        let mut state = lock.lock();
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.in_flight == 0 {
            state.done = true;
            cvar.notify_all();
            break;
        }
        if added > 0 && state.waiting_workers > 0 {
            if added == 1 {
                cvar.notify_one();
            } else {
                cvar.notify_all();
            }
        }
    }
}

/// 基于有界 `crossbeam-deque` LIFO 工作窃取池的并行目录遍历器。
struct ParallelDirWalker {
    /// 有界工作线程数（`2..=4`）。
    num_threads: usize,
    /// 共享只读上下文与取消/唤醒原语。
    ctx: Arc<WalkSharedContext>,
}

impl ParallelDirWalker {
    /// 构造共享给定取消令牌与空闲原语的并行目录遍历器。
    fn new(
        excludes: ExcludeMatcher,
        external_stop: Arc<AtomicBool>,
        local_stop: Arc<AtomicBool>,
        idle: Arc<(Mutex<IdleState>, Condvar)>,
        root_dev: Option<u64>,
    ) -> Self {
        Self {
            num_threads: walker_pool_threads(),
            ctx: Arc::new(WalkSharedContext {
                excludes,
                external_stop,
                local_stop,
                idle,
                root_dev,
            }),
        }
    }

    /// 在给定 `thread::scope` 内派生全部工作线程并释放发送端副本（worker 全退出后接收端自动 EOF）。
    fn spawn_workers<'scope>(
        &self,
        scope: &'scope Scope<'scope, '_>,
        initial_job: DirJob,
        tx: Sender<WalkBatch>,
    ) {
        let workers: Vec<Worker<DirJob>> =
            (0..self.num_threads).map(|_| Worker::new_lifo()).collect();
        let stealers: Arc<[Stealer<DirJob>]> = workers.iter().map(Worker::stealer).collect();

        {
            let (lock, _) = &*self.ctx.idle;
            let mut state = lock.lock();
            state.in_flight = 1;
            state.waiting_workers = 0;
            state.done = self.ctx.is_stopped();
        }
        if self.ctx.is_stopped() {
            drop(tx);
            return;
        }

        let mut iter = workers.into_iter();
        let first_worker = iter.next().expect("walker pool has at least 2 threads");
        first_worker.push(initial_job);

        for (idx, worker) in std::iter::once(first_worker).chain(iter).enumerate() {
            let ctx = Arc::clone(&self.ctx);
            let stealers = Arc::clone(&stealers);
            let tx_clone = tx.clone();
            scope.spawn(move || {
                worker_loop(idx, worker, &stealers, &ctx, tx_clone);
            });
        }
        drop(tx);
    }
}

/// 基于 [`ParallelDirWalker`] 的流式 [`BootstrapStream`] 实现，供 `LocalIndexEngine` 冷启动与增量对账使用。
///
/// - 冷启动（`reconcile_source == None`）跳过 `seen_ids` 集合分配，仅维护临时目录映射 `dir_ids`；
/// - 对账模式（`reconcile_source == Some(...)`）经 [`ParentChildLookupCache`] 保持既有 `EntryId` 稳定，
///   并记录 `seen_ids` 供结束后差集删旧；
/// - `Drop` 严格按「置位 `local_stop` -> 唤醒 `IdleState` 条件变量 -> 丢弃 `rx` -> `join` 协调线程」顺序回收，
///   确保零后台线程泄漏且绝不误改写调用方共享的 `external_stop`。
pub struct LocalBootstrapStream {
    /// 待索引根目录路径。
    root: PathBuf,
    /// 所属多根配置联合哈希。
    roots_hash: [u8; 32],
    /// 单卷轻量级合成 ID 分配器与未扫描目录追踪器。
    tracker: Arc<Mutex<VolumeTracker>>,
    /// 对账只读查询源 `(store, volume_key)`：`None` 表示冷启动建库，`Some` 表示复用既有 `EntryId` 对账。
    reconcile_source: Option<(Arc<RwLock<IndexStore>>, VolumeKey)>,
    /// 遍历期间临时的**仅目录**路径映射 `(parent_id, folded_name) -> dir_entry_id`（流释放即归零）。
    dir_ids: FxHashMap<(EntryId, Box<[u8]>), EntryId>,
    /// 对账期间临时的父目录子项 O(1) 查找缓存（冷启动不占用内存，流释放即归零）。
    lookup_cache: ParentChildLookupCache,
    /// 调用方共享的外部取消令牌（只读）。
    external_stop: Arc<AtomicBool>,
    /// 当前遍历流私有的取消令牌（仅在早停或 `Drop` 时置位，避免污染引擎级 `stop`）。
    local_stop: Arc<AtomicBool>,
    /// 与工作线程共享的空闲同步原语。
    idle: Arc<(Mutex<IdleState>, Condvar)>,
    /// 单次 [`BootstrapStream::next_batch`] 上限。
    batch_size: usize,
    /// 是否已发出根目录首记录。
    emitted_root: bool,
    /// 有界批通道接收端（完成或中止后置 `None`）。
    rx: Option<Receiver<WalkBatch>>,
    /// 当前尚未完全消费的批内剩余记录迭代器。
    pending_batch: std::vec::IntoIter<WalkedRawEntry>,
    /// 后台协调线程句柄（内部以 `std::thread::scope` 管理所有工作线程生命周期）。
    producer: Option<JoinHandle<()>>,
    /// 对账遍历实际访问到的全量 [`EntryId`]；冷启动保持 `None` 以避免无用集合内存开销。
    seen_ids: Option<FxHashSet<EntryId>>,
}

impl LocalBootstrapStream {
    /// 为冷启动建库创建流式并行引导采集流（`seen_ids = None`，仅缓存临时目录路径映射）。
    ///
    /// - `root`：待扫描根目录路径；
    /// - `excludes`：排除规则匹配器；
    /// - `roots_hash`：配置指纹；
    /// - `tracker`：单卷合成标识追踪器；
    /// - `stop`：外部协作取消令牌。
    ///
    /// # 错误
    /// 当 `root` 不存在、不是目录或协调线程创建失败时返回错误。
    pub fn new_cold(
        root: PathBuf,
        excludes: &ExcludeMatcher,
        roots_hash: [u8; 32],
        tracker: Arc<Mutex<VolumeTracker>>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceError> {
        Self::build(root, excludes, roots_hash, tracker, None, stop)
    }

    /// 为快照恢复对账或手动重扫创建流式并行采集流（复用既有 `EntryId` 并记录 `seen_ids`）。
    ///
    /// - `root`：待扫描根目录路径；
    /// - `excludes`：排除规则匹配器；
    /// - `roots_hash`：配置指纹；
    /// - `tracker`：单卷合成标识追踪器；
    /// - `store`：共享多卷索引容器（仅在每批解析阶段持短读锁）；
    /// - `volume_key`：目标卷标识；
    /// - `stop`：外部协作取消令牌。
    ///
    /// # 错误
    /// 当 `root` 不存在、不是目录或协调线程创建失败时返回错误。
    pub fn new_reconcile(
        root: PathBuf,
        excludes: &ExcludeMatcher,
        roots_hash: [u8; 32],
        tracker: Arc<Mutex<VolumeTracker>>,
        store: Arc<RwLock<IndexStore>>,
        volume_key: VolumeKey,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceError> {
        Self::build(
            root,
            excludes,
            roots_hash,
            tracker,
            Some((store, volume_key)),
            stop,
        )
    }

    /// 内部统一构造入口：启动单一协调线程并在其中以 `std::thread::scope` 驱动有界工作窃取池。
    fn build(
        root: PathBuf,
        excludes: &ExcludeMatcher,
        roots_hash: [u8; 32],
        tracker: Arc<Mutex<VolumeTracker>>,
        reconcile_source: Option<(Arc<RwLock<IndexStore>>, VolumeKey)>,
        external_stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceError> {
        if !is_existing_dir(&root) {
            return Err(SourceError::Unavailable(format!(
                "local root directory does not exist: {}",
                root.display()
            )));
        }

        let local_stop = Arc::new(AtomicBool::new(false));
        let idle = Arc::new((Mutex::new(IdleState::new()), Condvar::new()));
        let root_dev = read_unix_root_dev(&root);
        let walker = ParallelDirWalker::new(
            excludes.clone(),
            Arc::clone(&external_stop),
            Arc::clone(&local_stop),
            Arc::clone(&idle),
            root_dev,
        );
        let (tx, rx) = bounded(2 * walker.num_threads);
        let initial_job = DirJob {
            abs_path: root.clone(),
            rel_prefix: Arc::from([] as [CompactName; 0]),
        };
        let producer = thread::Builder::new()
            .name("filesearch-local-walk".to_string())
            .spawn(move || {
                thread::scope(|scope| {
                    walker.spawn_workers(scope, initial_job, tx);
                });
            })
            .map_err(|e| SourceError::Io(format!("启动本地目录遍历协调线程失败: {e}")))?;

        let seen_ids = reconcile_source.as_ref().map(|_| {
            let mut set = FxHashSet::default();
            set.insert(ROOT_ENTRY_ID);
            set
        });
        Ok(Self {
            root,
            roots_hash,
            tracker,
            reconcile_source,
            dir_ids: FxHashMap::default(),
            lookup_cache: ParentChildLookupCache::new(),
            external_stop,
            local_stop,
            idle,
            batch_size: DEFAULT_BOOTSTRAP_BATCH_SIZE,
            emitted_root: false,
            rx: Some(rx),
            pending_batch: Vec::new().into_iter(),
            producer: Some(producer),
            seen_ids,
        })
    }

    /// 消费并返回本次遍历所见全部 [`EntryId`] 集合（冷启动模式下返回 `None`）。
    pub fn into_seen_ids(mut self) -> Option<FxHashSet<EntryId>> {
        self.seen_ids.take()
    }

    /// 判断外部或本地停止标志是否已置位。
    #[inline]
    fn is_stopped(&self) -> bool {
        self.local_stop.load(Ordering::Acquire) || self.external_stop.load(Ordering::Acquire)
    }

    /// 安全终止后台工作线程：置位局部取消 -> 唤醒空闲条件变量 -> 丢弃通道接收端 -> `join` 协调线程。
    fn shutdown(&mut self) {
        self.local_stop.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.idle;
            lock.lock().done = true;
            cvar.notify_all();
        }
        self.pending_batch = Vec::new().into_iter();
        // 先释放接收端解除通道背压，使阻塞在 `tx.send` 的工作线程立即退出。
        drop(self.rx.take());
        if let Some(handle) = self.producer.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LocalBootstrapStream {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl BootstrapStream for LocalBootstrapStream {
    fn next_batch(&mut self) -> Result<Option<BootstrapBatch>, SourceError> {
        if self.is_stopped() {
            self.shutdown();
            return Ok(None);
        }

        let mut records = Vec::new();
        if !self.emitted_root {
            self.emitted_root = true;
            let root_meta = fs::metadata(&self.root).ok();
            let root_mtime = root_meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(system_time_to_filetime);
            #[cfg(windows)]
            let root_attributes = {
                use std::os::windows::fs::MetadataExt;
                root_meta.as_ref().map(MetadataExt::file_attributes)
            };
            #[cfg(not(windows))]
            let root_attributes = None;
            records.push(EntryRecord {
                entry_id: ROOT_ENTRY_ID,
                parent_id: EntryId(0),
                name: CompactName::from_utf8(""),
                is_dir: true,
                size: None,
                modified_ft: root_mtime,
                attributes: root_attributes,
            });
        }

        // 先在完全无锁状态下从有界通道拉取本批原始目录项，避免持锁等待磁盘 I/O。
        let remaining = self.batch_size.saturating_sub(records.len());
        let mut raw_entries = Vec::with_capacity(remaining);
        while raw_entries.len() < remaining {
            if self.is_stopped() {
                self.shutdown();
                break;
            }
            if let Some(entry) = self.pending_batch.next() {
                raw_entries.push(entry);
                continue;
            }
            let Some(rx) = self.rx.as_ref() else {
                break;
            };
            match rx.recv() {
                Ok(batch) => {
                    if let Some(vec) = batch.lock().take() {
                        self.pending_batch = vec.into_iter();
                    }
                }
                Err(_) => {
                    self.rx = None;
                    break;
                }
            }
        }

        if !raw_entries.is_empty() {
            // 严格遵守先 `store.read()` 后 `tracker.lock()` 的加锁顺序；冷启动全程不触碰 `store`。
            let store_guard = self
                .reconcile_source
                .as_ref()
                .map(|(store, _)| store.read());
            let existing_vol = store_guard
                .as_deref()
                .zip(self.reconcile_source.as_ref())
                .and_then(|(guard, (_, key))| guard.get(key));
            let mut tracker = self.tracker.lock();

            for entry in &raw_entries {
                append_walked_entry_records(
                    entry,
                    existing_vol.map(|vol| (vol, &mut self.lookup_cache)),
                    &mut self.dir_ids,
                    &mut tracker,
                    self.seen_ids.as_mut(),
                    &mut records,
                );
            }
        }

        if records.is_empty() {
            Ok(None)
        } else {
            Ok(Some(BootstrapBatch {
                records,
                estimated_total: None,
            }))
        }
    }

    fn into_cursor(self: Box<Self>) -> Result<(EntryId, SyncCursor), SourceError> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Ok((
            ROOT_ENTRY_ID,
            SyncCursor::LocalWatch {
                roots_hash: self.roots_hash,
                snapshot_unix_secs: now_unix,
            },
        ))
    }
}

/// 在无锁状态下使用 [`ParallelDirWalker`] 递归采集给定新建子目录的全部条目，并按 `chunk_size` 分块回调。
///
/// 工作线程在 `std::thread::scope` 内运行且在 `on_chunk` 之外完成全部磁盘 I/O 与元数据采集；
/// 调用方仅在 `on_chunk` 回调内短暂获取写锁分块写入 `VolumeIndex`。
///
/// 入参：
/// - `root` / `canonical_root`：所属监控根目录及其规范物理路径；
/// - `subtree_dir`：待递归补扫的新建目录路径；
/// - `excludes`：排除规则匹配器；
/// - `stop`：外部协作式停止标记；
/// - `chunk_size`：单次回调提交的分块条目上限（至少为 `1`）；
/// - `on_chunk`：消费每块 [`WalkedRawEntry`] 切片的提交闭包。
pub(crate) fn walk_created_subtree(
    root: &Path,
    canonical_root: Option<&Path>,
    subtree_dir: &Path,
    excludes: &ExcludeMatcher,
    stop: &Arc<AtomicBool>,
    chunk_size: usize,
    mut on_chunk: impl FnMut(&[WalkedRawEntry]),
) {
    let Some(base_os_comps) = strip_relative_components(root, canonical_root, subtree_dir) else {
        return;
    };
    let base_prefix: Vec<CompactName> = base_os_comps
        .into_iter()
        .map(os_str_to_compact_name)
        .collect();
    if base_prefix.iter().any(|c| c.as_bytes().is_empty()) {
        return;
    }

    let chunk_cap = chunk_size.max(1);
    let mut chunk = Vec::with_capacity(chunk_cap.min(DEFAULT_BOOTSTRAP_BATCH_SIZE));
    let local_stop = Arc::new(AtomicBool::new(false));
    let idle = Arc::new((Mutex::new(IdleState::new()), Condvar::new()));
    let root_dev = read_unix_root_dev(root).or_else(|| read_unix_root_dev(subtree_dir));
    let walker = ParallelDirWalker::new(
        excludes.clone(),
        Arc::clone(stop),
        Arc::clone(&local_stop),
        idle,
        root_dev,
    );
    let (tx, rx) = bounded(2 * walker.num_threads);
    let initial_job = DirJob {
        abs_path: subtree_dir.to_path_buf(),
        rel_prefix: Arc::from(base_prefix),
    };

    thread::scope(|scope| {
        walker.spawn_workers(scope, initial_job, tx);
        for batch in &rx {
            if walker.ctx.is_stopped() {
                walker.ctx.signal_done();
                break;
            }
            let Some(vec) = batch.lock().take() else {
                continue;
            };
            for entry in vec {
                if walker.ctx.is_stopped() {
                    walker.ctx.signal_done();
                    break;
                }
                chunk.push(entry);
                if chunk.len() >= chunk_cap {
                    on_chunk(&chunk);
                    chunk.clear();
                }
            }
            if walker.ctx.is_stopped() {
                walker.ctx.signal_done();
                break;
            }
        }
        // 若提前停止，显式唤醒工作线程并释放接收端背压，避免 `thread::scope` 退出等待阻塞。
        if walker.ctx.is_stopped() {
            walker.ctx.signal_done();
        }
        drop(rx);
    });

    if !chunk.is_empty() && !stop.load(Ordering::Acquire) && !local_stop.load(Ordering::Acquire) {
        on_chunk(&chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id_map::PATH_CASE_SENSITIVE;
    use tempfile::TempDir;

    #[test]
    fn parent_child_lookup_cache_classifies_empty_dirs_caches_preexisting_once_and_evicts_lru() {
        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(r"C:\Test\");
        let mut records = vec![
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
                name: CompactName::from_utf8("empty_dir"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(3),
                parent_id: ROOT_ENTRY_ID,
                name: CompactName::from_utf8("flat_dir"),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(4),
                parent_id: EntryId(3),
                name: CompactName::from_utf8("cafe.txt"),
                is_dir: false,
                size: Some(1),
                modified_ft: None,
                attributes: None,
            },
            EntryRecord {
                entry_id: EntryId(5),
                parent_id: EntryId(3),
                name: CompactName::from_utf8("caf\u{00E9}.txt"),
                is_dir: false,
                size: Some(2),
                modified_ft: None,
                attributes: None,
            },
        ];
        // 额外构造超过缓存上限的父目录以验证 LRU 淘汰不越界。
        let mut next_id = 10u64;
        let mut extra_parents = Vec::new();
        for i in 0..(MAX_PREEXISTING_PARENT_CACHE + 5) {
            let dir_id = EntryId(next_id);
            let child_id = EntryId(next_id + 1);
            next_id += 2;
            extra_parents.push((dir_id, child_id));
            records.push(EntryRecord {
                entry_id: dir_id,
                parent_id: ROOT_ENTRY_ID,
                name: CompactName::from_utf8(format!("p_{i}")),
                is_dir: true,
                size: None,
                modified_ft: None,
                attributes: None,
            });
            records.push(EntryRecord {
                entry_id: child_id,
                parent_id: dir_id,
                name: CompactName::from_utf8("item.txt"),
                is_dir: false,
                size: Some(1),
                modified_ft: None,
                attributes: None,
            });
        }
        vol.apply_bootstrap(&records, None);

        let mut cache = ParentChildLookupCache::new();
        // 1. 空目录连续查找 1,000 次新文件，不触发任何子链构建扫描。
        for i in 0..1000 {
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(2), format!("new_{i}.txt").as_bytes()),
                None
            );
        }
        assert_eq!(cache.children_scan_count(), 0);
        assert!(cache.fresh_empty_dirs.contains(&EntryId(2)));

        // 2. 含既有子项的扁平目录连续查找 1,000 次仅扫描子链 1 次，且严格区分重音符号。
        assert_eq!(
            cache.lookup_existing(&vol, EntryId(3), b"cafe.txt"),
            Some(EntryId(4))
        );
        #[cfg(windows)]
        {
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(3), b"CAFE.TXT"),
                Some(EntryId(4))
            );
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(3), "CAF\u{00C9}.TXT".as_bytes()),
                Some(EntryId(5))
            );
        }
        for i in 0..1000 {
            assert_eq!(
                cache.lookup_existing(&vol, EntryId(3), format!("miss_{i}.txt").as_bytes()),
                None
            );
        }
        assert_eq!(cache.children_scan_count(), 1);

        // 3. 超过 MAX_PREEXISTING_PARENT_CACHE 个活跃父目录时缓存长度保持有界。
        for &(dir_id, child_id) in &extra_parents {
            assert_eq!(
                cache.lookup_existing(&vol, dir_id, b"item.txt"),
                Some(child_id)
            );
        }
        assert!(cache.preexisting_parents.len() <= MAX_PREEXISTING_PARENT_CACHE);
    }

    #[test]
    fn parallel_dir_walker_collects_metadata_and_skips_excluded_dirs() {
        let temp = TempDir::new().expect("create tempdir");
        let sub = temp.path().join("sub");
        let excluded = temp.path().join(".git");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&excluded).unwrap();
        fs::write(sub.join("payload.bin"), vec![42u8; 1234]).unwrap();
        fs::write(excluded.join("ignored.txt"), b"skip").unwrap();

        let excludes = ExcludeMatcher::new(&[".git".to_string()]);
        let stop = Arc::new(AtomicBool::new(false));
        let mut entries = Vec::new();
        let root_dev = read_unix_root_dev(temp.path());
        let local_stop = Arc::new(AtomicBool::new(false));
        let idle = Arc::new((Mutex::new(IdleState::new()), Condvar::new()));
        let walker = ParallelDirWalker::new(excludes, stop, local_stop, idle, root_dev);
        let (tx, rx) = bounded(2 * walker.num_threads);
        let initial_job = DirJob {
            abs_path: temp.path().to_path_buf(),
            rel_prefix: Arc::from([] as [CompactName; 0]),
        };
        thread::scope(|scope| {
            walker.spawn_workers(scope, initial_job, tx);
            for batch in rx {
                if let Some(vec) = batch.lock().take() {
                    entries.extend(vec);
                }
            }
        });

        let file = entries
            .iter()
            .find(|e| {
                e.rel_components
                    .last()
                    .is_some_and(|n| n.as_bytes() == b"payload.bin")
            })
            .expect("payload.bin must be visited");
        assert_eq!(file.size, Some(1234));
        assert!(file.modified_ft.is_some());
        #[cfg(windows)]
        assert!(file.attributes.is_some());
        #[cfg(not(windows))]
        assert_eq!(file.attributes, None);

        let dir = entries
            .iter()
            .find(|e| {
                e.rel_components
                    .last()
                    .is_some_and(|n| n.as_bytes() == b"sub")
            })
            .expect("sub dir must be visited");
        assert_eq!(dir.size, None);
        assert!(dir.modified_ft.is_some());

        assert!(
            entries.iter().all(|e| {
                e.rel_components
                    .last()
                    .is_none_or(|n| n.as_bytes() != b"ignored.txt")
            }),
            "excluded directory children must not be visited"
        );
    }

    #[test]
    fn bootstrap_stream_cold_boot_skips_seen_ids_and_caches_dirs_only_while_reconcile_preserves_ids()
     {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let sub = root.join("docs").join("nested");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("top.txt"), b"top").unwrap();
        fs::write(root.join("docs").join("a.txt"), b"a").unwrap();
        fs::write(sub.join("b.txt"), b"b").unwrap();

        let excludes = ExcludeMatcher::default();
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID)));

        // 1. 冷启动：seen_ids 必须为 None，且 dir_ids 仅包含 2 个目录（docs 与 nested），不含任何文件。
        let mut cold_stream = LocalBootstrapStream::new_cold(
            root.clone(),
            &excludes,
            [1u8; 32],
            Arc::clone(&tracker),
            Arc::clone(&stop),
        )
        .unwrap();
        assert!(cold_stream.seen_ids.is_none());

        let vol_key = VolumeKey::from_bytes([9u8; 16]);
        let mut vol = VolumeIndex::with_root(ROOT_ENTRY_ID);
        vol.set_mount_prefix(format!("{}\\", root.display()));
        while let Some(batch) = cold_stream.next_batch().unwrap() {
            vol.apply_bootstrap_batch(&batch.records);
        }
        assert_eq!(
            cold_stream.dir_ids.len(),
            2,
            "cold boot dir_ids must only store directories, never files"
        );
        assert!(cold_stream.into_seen_ids().is_none());
        assert!(
            !stop.load(Ordering::Acquire),
            "dropping LocalBootstrapStream must not set caller's shared stop flag"
        );
        vol.finish_bootstrap(None);

        let docs_idx = vol
            .find_child(vol.root(), b"docs", PATH_CASE_SENSITIVE)
            .unwrap();
        let a_idx = vol
            .find_child(docs_idx, b"a.txt", PATH_CASE_SENSITIVE)
            .unwrap();
        let orig_docs_id = EntryId(vol.entry(docs_idx).frn().0);
        let orig_a_id = EntryId(vol.entry(a_idx).frn().0);

        // 离线新增一个文件，准备对账。
        fs::write(sub.join("offline_new.txt"), b"new").unwrap();

        let mut store_inner = IndexStore::new();
        store_inner.insert_volume(vol_key, vol);
        let store = Arc::new(RwLock::new(store_inner));
        let tracker2 = Arc::new(Mutex::new(VolumeTracker::from_volume_index(
            store.read().get(&vol_key).unwrap(),
        )));

        // 2. 对账模式：seen_ids 为 Some，既有条目复用原 EntryId，新条目分配新 ID。
        let mut rec_stream = LocalBootstrapStream::new_reconcile(
            root,
            &excludes,
            [1u8; 32],
            tracker2,
            Arc::clone(&store),
            vol_key,
            stop,
        )
        .unwrap();
        let mut collected = Vec::new();
        while let Some(batch) = rec_stream.next_batch().unwrap() {
            collected.extend(batch.records);
        }
        let seen = rec_stream
            .into_seen_ids()
            .expect("reconcile stream must collect seen_ids");

        let docs_rec = collected
            .iter()
            .find(|r| r.name.as_bytes() == b"docs")
            .unwrap();
        let a_rec = collected
            .iter()
            .find(|r| r.name.as_bytes() == b"a.txt")
            .unwrap();
        let new_rec = collected
            .iter()
            .find(|r| r.name.as_bytes() == b"offline_new.txt")
            .unwrap();
        assert_eq!(docs_rec.entry_id, orig_docs_id);
        assert_eq!(a_rec.entry_id, orig_a_id);
        assert!(seen.contains(&orig_docs_id));
        assert!(seen.contains(&orig_a_id));
        assert!(seen.contains(&new_rec.entry_id));
        assert_ne!(new_rec.entry_id, orig_docs_id);
        assert_ne!(new_rec.entry_id, orig_a_id);
    }

    #[cfg(windows)]
    #[test]
    fn strip_relative_components_folds_non_ascii_windows_root_prefix() {
        let root = Path::new(r"C:\Übung\Docs");
        let path = Path::new(r"c:\übung\docs\sub\note.txt");
        let rel = strip_relative_components(root, None, path)
            .expect("non-ASCII case-folded Windows root prefix must match");
        assert_eq!(rel, vec![OsStr::new("sub"), OsStr::new("note.txt")]);
    }

    #[test]
    fn exclude_matcher_supports_exact_single_glob_path_glob_and_invalid_gracefully() {
        let rules = vec![
            ".git".to_string(),
            "*.tmp".to_string(),
            "build/cache".to_string(),
            r"build\win_cache".to_string(),
            "**/dist".to_string(),
            "[unclosed".to_string(),
        ];
        let matcher = ExcludeMatcher::new(&rules);

        // 精确目录名仅排除目录本身及其后代，不误伤同名普通文件。
        assert!(matcher.is_excluded_rel_components(&[OsStr::new(".git")], true));
        assert!(
            matcher.is_excluded_rel_components(&[OsStr::new(".git"), OsStr::new("HEAD")], false)
        );
        assert!(!matcher.is_excluded_rel_components(&[OsStr::new(".git")], false));

        // 单段通配符同时匹配根目录与嵌套目录；Windows 下预折叠忽略大小写，Unix 区分大小写。
        assert!(matcher.is_excluded_rel_components(&[OsStr::new("foo.tmp")], false));
        assert!(matcher.is_excluded_compact(&[CompactName::from_utf8("foo.tmp")], false));
        #[cfg(windows)]
        assert!(
            matcher.is_excluded_rel_components(&[OsStr::new("sub"), OsStr::new("BAR.TMP")], false)
        );
        #[cfg(not(windows))]
        {
            assert!(
                matcher
                    .is_excluded_rel_components(&[OsStr::new("sub"), OsStr::new("bar.tmp")], false)
            );
            assert!(
                !matcher
                    .is_excluded_rel_components(&[OsStr::new("sub"), OsStr::new("BAR.TMP")], false)
            );
        }

        // 多段路径 glob（正/反斜杠归一化）仅匹配相对根路径及其子树，不匹配 other/build/cache。
        assert!(
            matcher.is_excluded_rel_components(&[OsStr::new("build"), OsStr::new("cache")], true)
        );
        assert!(matcher.is_excluded_rel_components(
            &[
                OsStr::new("build"),
                OsStr::new("cache"),
                OsStr::new("x.dat")
            ],
            false
        ));
        assert!(matcher.is_excluded_rel_components(
            &[
                OsStr::new("build"),
                OsStr::new("win_cache"),
                OsStr::new("y.dat")
            ],
            false
        ));
        assert!(!matcher.is_excluded_rel_components(
            &[
                OsStr::new("other"),
                OsStr::new("build"),
                OsStr::new("cache")
            ],
            true
        ));

        // **/dist 匹配任意层级 dist 及其子树。
        assert!(matcher.is_excluded_rel_components(&[OsStr::new("pkg"), OsStr::new("dist")], true));
        assert!(matcher.is_excluded_rel_components(
            &[OsStr::new("pkg"), OsStr::new("dist"), OsStr::new("app.js")],
            false
        ));

        // 更改 glob 规则必须改变 sorted_keys()，触发快照配置指纹失效对账。
        let other = ExcludeMatcher::new(&[".git".to_string(), "*.log".to_string()]);
        assert_ne!(matcher.sorted_keys(), other.sorted_keys());
    }

    #[test]
    fn walker_skips_cachedir_tag_subdir_but_not_root() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let sub_cache = root.join("sub_cache");
        fs::create_dir_all(&sub_cache).unwrap();
        fs::write(
            root.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(root.join("keep.txt"), b"keep").unwrap();
        fs::write(
            sub_cache.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(sub_cache.join("skip.txt"), b"skip").unwrap();

        let excludes = ExcludeMatcher::default();
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID)));
        let mut stream =
            LocalBootstrapStream::new_cold(root, &excludes, [2u8; 32], tracker, stop).unwrap();
        let mut names = Vec::new();
        while let Some(batch) = stream.next_batch().unwrap() {
            for rec in batch.records {
                names.push(rec.name.as_bytes().to_vec());
            }
        }
        assert!(names.iter().any(|n| n == b"keep.txt"));
        assert!(
            names.iter().all(|n| n != b"skip.txt"),
            "children inside CACHEDIR.TAG subdirectory must be pruned"
        );
    }

    #[cfg(windows)]
    #[test]
    fn walker_populates_windows_attributes_and_blocks_reparse_points() {
        use std::process::Command;

        /// 退出作用域时恢复只读文件写权限，确保测试断言失败时临时目录仍可正常删除。
        struct ResetReadonlyGuard(PathBuf);
        impl Drop for ResetReadonlyGuard {
            fn drop(&mut self) {
                if let Ok(meta) = fs::metadata(&self.0) {
                    let mut perms = meta.permissions();
                    // Windows 测试夹具在清理阶段需解除临时只读文件属性以便 TempDir 删除。
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&self.0, perms);
                }
            }
        }

        let temp = TempDir::new().expect("create tempdir");
        let outside = TempDir::new().expect("create outside tempdir");
        let root = temp.path().to_path_buf();
        let ro_file = root.join("readonly.txt");
        let rw_file = root.join("writable.txt");
        fs::write(&ro_file, b"ro").unwrap();
        fs::write(&rw_file, b"rw").unwrap();
        let mut perms = fs::metadata(&ro_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_file, perms).unwrap();
        let _reset_guard = ResetReadonlyGuard(ro_file);

        fs::write(outside.path().join("outside_secret.txt"), b"secret").unwrap();
        let junction = root.join("junc");
        let _ = Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &outside.path().to_string_lossy(),
            ])
            .output();

        let excludes = ExcludeMatcher::default();
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID)));
        let mut stream =
            LocalBootstrapStream::new_cold(root.clone(), &excludes, [3u8; 32], tracker, stop)
                .unwrap();
        let mut records = Vec::new();
        while let Some(batch) = stream.next_batch().unwrap() {
            records.extend(batch.records);
        }

        let ro_rec = records
            .iter()
            .find(|r| r.name.as_bytes() == b"readonly.txt")
            .expect("readonly.txt must be indexed");
        assert!(
            ro_rec.attributes.is_some_and(|a| a != 0),
            "Windows walker must populate EntryRecord.attributes"
        );
        assert!(
            records
                .iter()
                .all(|r| r.name.as_bytes() != b"outside_secret.txt"),
            "Windows directory junction must not be descended into"
        );

        let engine = crate::LocalIndexEngine::start(vec![root], Vec::new(), PathBuf::new());
        assert!(engine.wait_ready(std::time::Duration::from_secs(5)));
        let cancel = AtomicBool::new(false);
        let resp = engine.query(
            "attrib:r",
            20,
            filesearch_core::proto::SortMode::LauncherRelevance,
            false,
            &cancel,
        );
        assert!(
            resp.hits.iter().any(|h| h.name == "readonly.txt"),
            "attrib:r query must find readonly.txt"
        );
        assert!(
            resp.hits.iter().all(|h| h.name != "writable.txt"),
            "attrib:r query must not match writable.txt"
        );
    }

    #[test]
    fn unix_same_filesystem_guard_rejects_different_device() {
        assert!(should_descend_unix_dev(None, 42));
        assert!(should_descend_unix_dev(Some(7), 7));
        assert!(!should_descend_unix_dev(Some(7), 8));
    }

    #[test]
    fn bootstrap_stream_drop_mid_scan_joins_workers_cleanly() {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().to_path_buf();
        for d in 0..50 {
            let dir = root.join(format!("d_{d:02}"));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..22 {
                fs::write(dir.join(format!("f_{f:02}.txt")), b"data").unwrap();
            }
        }

        let excludes = ExcludeMatcher::default();
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(VolumeTracker::new(ROOT_ENTRY_ID)));
        let mut stream =
            LocalBootstrapStream::new_cold(root, &excludes, [4u8; 32], tracker, stop).unwrap();
        stream.batch_size = 16;
        let first = stream.next_batch().unwrap();
        assert!(first.is_some());

        let started = std::time::Instant::now();
        drop(stream);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "dropping LocalBootstrapStream mid-scan must join workers promptly"
        );
    }
}
