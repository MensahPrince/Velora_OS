// ============================================================
// memory.rs
// malloc and the others, on the process's heap.
// ============================================================

use crate::errors::{ENOMEM, set_errno};
use crate::kernel32::*;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use nt::heap::ZERO_MEMORY;

unsafe fn allocate(size: usize, flags: u32) -> *mut u8 {
    // SAFETY: the process always has its heap.
    let block = unsafe { HeapAlloc(GetProcessHeap(), flags, size) };
    if block.is_null() {
        set_errno(ENOMEM);
    }
    block
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn malloc(size: usize) -> *mut u8 {
    unsafe { allocate(size, 0) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(size) => unsafe { allocate(size, ZERO_MEMORY) },
        None => {
            set_errno(ENOMEM);
            null_mut()
        }
    }
}

/// With a size of 0 it frees the block, as Microsoft's does.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn realloc(block: *mut u8, size: usize) -> *mut u8 {
    // SAFETY: the heap checks that the block is one of its own.
    unsafe {
        if block.is_null() {
            return malloc(size);
        }
        if size == 0 {
            free(block);
            return null_mut();
        }
        let moved = HeapReAlloc(GetProcessHeap(), 0, block, size);
        if moved.is_null() {
            set_errno(ENOMEM);
        }
        moved
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free(block: *mut u8) {
    if !block.is_null() {
        // SAFETY: as in realloc.
        unsafe { HeapFree(GetProcessHeap(), 0, block) };
    }
}

struct ProcessHeap;

#[global_allocator]
static ALLOCATOR: ProcessHeap = ProcessHeap;

// SAFETY: that's what a heap is. Its blocks are at multiples of 16, and
// nothing in here needs more.
unsafe impl GlobalAlloc for ProcessHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > 16 { null_mut() } else { unsafe { malloc(layout.size()) } }
    }

    unsafe fn dealloc(&self, block: *mut u8, _layout: Layout) {
        unsafe { free(block) }
    }
}
