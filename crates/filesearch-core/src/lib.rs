//! Hare 内置高速文件搜索核心引擎（100% 纯 Rust、平台无关）。
//!
//! - [`source`]：数据源与增量契约（`VolumeKey`、`EntryId`、`EntryRecord`、`SyncCursor`、`VolumeDelta`、`VolumeStatus`、`BootstrapStream`）。
//! - [`index`]：去重名池（`NamePool` / `NameStore`）、父子邻接索引（`VolumeIndex`）与多卷聚合存储（`IndexStore`）。
//! - [`query`]：Everything 1.5 查询词法/语法分析与高性能求值引擎（含显式 `sort:` 与基线启动器相关性排序）。
//! - [`proto`]：二进制 v1 线协议与防拒绝服务分帧编解码器（单帧上限 16 MiB，强制主版本校验）。
//! - [`pinyin`]：懒加载、零 ASCII 开销的中文文件名全拼/首字母索引侧表。
//! - [`usn`] 与 [`layout`]：`NTFS` USN 日志与 `FILE_LAYOUT` 原始字节流无锁解析器（基于 `zerocopy`，零 `unsafe`）。
//! - [`filetime`]、[`fold`]、[`wtf8`]、[`types`]：跨平台时间转换、Unicode 大小写/变音符号折叠、WTF-8 与共享基础标识类型。

pub mod filetime;
pub mod fold;
pub mod highlight;
pub mod index;
pub mod layout;
pub mod pinyin;
pub mod proto;
pub mod query;
pub mod ranking;
pub mod snapshot;
pub mod source;
pub mod types;
pub mod usn;
pub mod wtf8;

pub use index::{IndexStore, NamePool, VolumeIndex};
pub use pinyin::NamePinyinSidecar;
pub use query::{QueryExecError, QueryOutput, QuerySpec};
pub use snapshot::{FORMAT_VERSION, SNAPSHOT_MAGIC, SnapshotError};
pub use source::{
    BootstrapBatch, BootstrapStream, CompactName, EntryId, EntryRecord, SourceError, SyncCursor,
    SyncLostReason, VolumeDelta, VolumeKey, VolumeStatus,
};

/// 初始化进程级全局 Rayon 线程池线程数上限（幂等：若全局线程池已存在则静默忽略）。
///
/// 应在启动任何 `filesearch-core` 索引或查询任务前调用，避免默认按全核数创建线程。
///
/// 参数：
/// - `threads`：全局 Rayon 线程池的最大工作线程数（至少为 `1`）。
pub fn init_global_rayon_pool(threads: usize) {
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build_global();
}

#[cfg(test)]
pub(crate) mod test_rng {
    /// 轻量级确定性伪随机数生成器（xorshift64*），供单元属性扫描测试使用。
    #[derive(Clone, Copy)]
    pub(crate) struct Rng(u64);

    impl Rng {
        pub(crate) fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        pub(crate) fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        pub(crate) fn u32(&mut self) -> u32 {
            (self.next_u64() >> 32) as u32
        }

        pub(crate) fn u16(&mut self) -> u16 {
            (self.next_u64() >> 48) as u16
        }

        pub(crate) fn u8(&mut self) -> u8 {
            (self.next_u64() >> 56) as u8
        }

        pub(crate) fn bool(&mut self) -> bool {
            (self.next_u64() & 1) == 1
        }

        pub(crate) fn weighted_bool(&mut self, percent: u32) -> bool {
            self.gen_usize(100) < percent as usize
        }

        pub(crate) fn gen_usize(&mut self, upper_exclusive: usize) -> usize {
            if upper_exclusive <= 1 {
                0
            } else {
                (self.next_u64() % upper_exclusive as u64) as usize
            }
        }

        pub(crate) fn range_usize(&mut self, min: usize, max_exclusive: usize) -> usize {
            min + self.gen_usize(max_exclusive.saturating_sub(min).max(1))
        }

        pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[self.gen_usize(items.len())]
        }
    }
}
