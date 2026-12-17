// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 守护进程全局内存分配器：小对象走 `mimalloc` 线程缓存，大块（>= [`LARGE`]）直走操作系统整页映射。
//!
//! 索引列与名池缓冲区生命周期长且体积大；超过 64 KiB 时直接走 `VirtualAlloc` / `VirtualFree`，
//! 避免 `mimalloc` 段级 slack 在全量扫描后长期滞留私有提交内存。

use std::alloc::{GlobalAlloc, Layout};

use mimalloc::MiMalloc;

/// 大块整页分配阈值（64 KiB，对齐 Windows 保留粒度）。
pub(crate) const LARGE: usize = 64 * 1024;

/// 守护进程混合全局分配器（小块 `mimalloc` + 大块 `VirtualAlloc` 整页）。
///
/// 仅在 `#[cfg(windows)]` 下的 `main.rs` 注册为 `#[global_allocator]`，不可用于其它 crate。
pub(crate) struct DaemonAlloc;

/// 依据 `size` 与 `align` 判断是否路由到操作系统整页映射路径。
#[inline]
fn paged(size: usize, align: usize) -> bool {
    size >= LARGE && align <= filesearch_winfs::PAGES_ALIGN
}

// SAFETY: 每块内存的分配与释放路径由其 Layout 唯一决定（`paged(size, align)`），
// 且 `realloc` 在跨越阈值时执行显式搬迁并从旧侧释放，保证分配器与释放器严格配对。
unsafe impl GlobalAlloc for DaemonAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if paged(layout.size(), layout.align()) {
            filesearch_winfs::map_pages(layout.size())
        } else {
            // SAFETY: 透传调用方提供的合法非零布局至 `MiMalloc`。
            unsafe { MiMalloc.alloc(layout) }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if paged(layout.size(), layout.align()) {
            // `VirtualAlloc` 新提交的匿名页由内核保证全零初始化。
            filesearch_winfs::map_pages(layout.size())
        } else {
            // SAFETY: 透传调用方提供的合法非零布局至 `MiMalloc`。
            unsafe { MiMalloc.alloc_zeroed(layout) }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if paged(layout.size(), layout.align()) {
            // SAFETY: 该布局的内存块必来自 `filesearch_winfs::map_pages`。
            unsafe { filesearch_winfs::unmap_pages(ptr) }
        } else {
            // SAFETY: 该布局的内存块必来自 `MiMalloc`。
            unsafe { MiMalloc.dealloc(ptr, layout) }
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let align = layout.align();
        let was = paged(layout.size(), align);
        let will = paged(new_size, align);
        if !was && !will {
            // SAFETY: 调整前后均属于 `MiMalloc` 小块路径。
            return unsafe { MiMalloc.realloc(ptr, layout, new_size) };
        }
        if was && will && new_size <= layout.size() {
            // 整页块收缩时直接退还尾部多余物理页，保留原基址不变。
            // SAFETY: `ptr` 来自 `map_pages` 且当前长度至少为 `layout.size()`。
            unsafe { filesearch_winfs::decommit_tail(ptr, new_size, layout.size()) };
            return ptr;
        }
        // SAFETY: `realloc` 调用契约保证 `new_size` 与原 `align` 组成合法布局。
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, align) };
        // SAFETY: 至少一侧大于等于 `LARGE`，故 `new_size` 或 `layout.size()` 非零。
        let new = unsafe { self.alloc(new_layout) };
        if !new.is_null() {
            // SAFETY: 新旧块均为存活且互不重叠的缓冲区，按较小长度拷贝后释放旧块。
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
        }
        new
    }
}

/// 强制回收 `mimalloc` 线程缓存与空闲段归还操作系统（在全量扫描/工作集修剪前调用）。
pub(crate) fn collect_allocator() {
    // SAFETY: `mi_collect` 不接收任何指针参数，官方契约允许在任意线程安全调用。
    unsafe { libmimalloc_sys::mi_collect(true) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(p: *mut u8, n: usize) {
        for i in (0..n).step_by(997) {
            // SAFETY: `i < n`，位于已分配存活块范围内。
            unsafe { *p.add(i) = (i % 251) as u8 };
        }
    }

    fn check(p: *const u8, n: usize) {
        for i in (0..n).step_by(997) {
            // SAFETY: 与 `fill` 一致，仅在有效范围内读取。
            assert_eq!(unsafe { *p.add(i) }, (i % 251) as u8, "byte {i}");
        }
    }

    #[test]
    fn realloc_keeps_the_bytes_on_every_path() {
        let a = DaemonAlloc;
        let sizes = [
            1000,
            LARGE - 1,
            LARGE,
            3 * LARGE + 5,
            LARGE + 1,
            200,
            5 * LARGE,
            64,
        ];
        let layout = Layout::from_size_align(sizes[0], 8).expect("valid layout");
        // SAFETY: 非零合法布局。
        let mut p = unsafe { a.alloc(layout) };
        let mut layout = layout;
        fill(p, layout.size());
        for &next in &sizes[1..] {
            // SAFETY: `p` 存活且与 `layout` 匹配，`next` 非零。
            p = unsafe { a.realloc(p, layout, next) };
            assert!(!p.is_null());
            check(p, layout.size().min(next));
            layout = Layout::from_size_align(next, 8).expect("valid next layout");
            fill(p, next);
        }
        // SAFETY: `p` 存活且与 `layout` 匹配。
        unsafe { a.dealloc(p, layout) };
    }

    #[test]
    fn large_zeroed_blocks_are_zero_and_aligned() {
        let a = DaemonAlloc;
        let layout = Layout::from_size_align(2 * LARGE + 3, 4096).expect("valid layout");
        // SAFETY: 非零合法布局。
        let p = unsafe { a.alloc_zeroed(layout) };
        assert!(!p.is_null());
        assert_eq!(p as usize % 4096, 0);
        // SAFETY: `p` 为长度为 `layout.size()` 的已提交内存块。
        let bytes = unsafe { std::slice::from_raw_parts(p, layout.size()) };
        assert!(bytes.iter().all(|&b| b == 0));
        // SAFETY: `p` 存活且与 `layout` 匹配。
        unsafe { a.dealloc(p, layout) };
    }

    #[test]
    fn over_aligned_large_blocks_stay_with_mimalloc() {
        assert!(!paged(4 * LARGE, 2 * filesearch_winfs::PAGES_ALIGN));
        let a = DaemonAlloc;
        let layout =
            Layout::from_size_align(4 * LARGE, 2 * filesearch_winfs::PAGES_ALIGN).expect("layout");
        // SAFETY: 非零合法布局。
        let p = unsafe { a.alloc(layout) };
        assert!(!p.is_null());
        assert_eq!(p as usize % layout.align(), 0);
        // SAFETY: `p` 存活且与 `layout` 匹配。
        unsafe { a.dealloc(p, layout) };
    }
}
