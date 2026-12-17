// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! 面向 `filesearch-daemon` 大内存索引列块的 `VirtualAlloc` / `VirtualFree` 整页分配封装。

use core::ffi::c_void;

use windows_sys::Win32::System::Memory::{VirtualAlloc, VirtualFree};

const MEM_COMMIT: u32 = 0x0000_1000;
const MEM_RESERVE: u32 = 0x0000_2000;
const MEM_DECOMMIT: u32 = 0x0000_4000;
const MEM_RELEASE: u32 = 0x0000_8000;
const PAGE_READWRITE: u32 = 0x04;

/// 内存提交与退还的页大小粒度（4 KiB）。
pub const PAGE_BYTES: usize = 4096;

/// [`map_pages`] 返回内存块的起始对齐粒度（Windows 分配粒度 64 KiB）。
pub const PAGES_ALIGN: usize = 64 * 1024;

/// 保留并提交 `bytes` 字节（按整页向上取整）的可读写清零内存块。
///
/// 参数：`bytes` 为请求字节数。
/// 返回：成功返回基址指针；内存不足或系统拒绝时返回空指针。
pub fn map_pages(bytes: usize) -> *mut u8 {
    // SAFETY: 向系统申请全新匿名读写页区，不触碰任何既有映射。
    unsafe {
        VirtualAlloc(
            core::ptr::null(),
            bytes,
            MEM_RESERVE | MEM_COMMIT,
            PAGE_READWRITE,
        ) as *mut u8
    }
}

/// 整体释放由 [`map_pages`] 分配的整块虚拟内存。
///
/// # Safety
/// `ptr` 必须是由 [`map_pages`] 返回且尚未释放的基址指针，释放后调用方不得再访问该内存块。
pub unsafe fn unmap_pages(ptr: *mut u8) {
    // SAFETY: `ptr` 为调用方保证存活的整块保留区基址，传 `dwSize = 0` 配合 `MEM_RELEASE` 释放全部保留区。
    unsafe { VirtualFree(ptr as *mut c_void, 0, MEM_RELEASE) };
}

/// 将由 [`map_pages`] 分配且总长为 `len` 的内存块在 `keep` 字节之后的整页物理内存退还给系统（保留虚拟地址空间）。
///
/// # Safety
/// `ptr` 必须指向至少 `len` 字节长的存活 [`map_pages`] 内存块，调用后不得访问超过 `keep` 的字节区域。
pub unsafe fn decommit_tail(ptr: *mut u8, keep: usize, len: usize) {
    let from = keep.next_multiple_of(PAGE_BYTES);
    let to = len.next_multiple_of(PAGE_BYTES);
    if from >= to {
        return;
    }
    // SAFETY: `[from, to)` 严格落于调用方持有的存活内存块内部且对齐至整页边界。
    unsafe { VirtualFree(ptr.add(from) as *mut c_void, to - from, MEM_DECOMMIT) };
}
