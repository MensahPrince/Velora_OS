// in src/allocator.rs


use linked_list_allocator::LockedHeap;

static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// The kernel heap, as the global allocator: `ALLOCATOR` with interrupts
/// kept off while its lock is held. `scheduler::reap_zombie` frees an
/// exited thread's kernel stack from inside `schedule()`, which the timer
/// interrupt calls; if that interrupt landed while the interrupted code was
/// itself allocating or freeing, the handler would spin on the heap's lock
/// forever. (Same reasoning as `memory::GlobalFrameAllocator`.)
struct InterruptSafeHeap;

unsafe impl core::alloc::GlobalAlloc for InterruptSafeHeap {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe { ALLOCATOR.alloc(layout) })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe { ALLOCATOR.dealloc(ptr, layout) })
    }
}

#[global_allocator]
static GLOBAL: InterruptSafeHeap = InterruptSafeHeap;

pub const HEAP_START: u64 = 0x4444_4444_0000;
// Bumped from the original 100 KiB: two 16 KiB kernel-thread stacks
// (src/scheduler) plus the scancode/task-executor queues and the boot-time
// demo allocations no longer fit comfortably in 100 KiB. Bumped again, from
// 1 MiB, alongside `scheduler::STACK_SIZE` quadrupling (16 KiB -> 64 KiB —
// see that constant's own doc comment for why): `MAX_THREADS` stacks at the
// new size could theoretically approach 1 MiB on their own, before anything
// else this kernel puts on the heap. 4 MiB is still tiny next to real RAM
// and leaves real headroom for more threads later.
// Bumped again, from 4 MiB: loading a program reads its whole file onto
// the heap first, and BusyBox alone is over 1 MiB (more, briefly, while
// the Vec holding it grows).
pub const HEAP_SIZE: u64 = 16 * 1024 * 1024; // 16 MiB

// in src/allocator.rs

use x86_64::{
    VirtAddr,
    structures::paging::{
        FrameAllocator, Mapper, Page, PageTableFlags, Size4KiB, mapper::MapToError,
    },
};

pub fn init_heap(
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), MapToError<Size4KiB>> {
    let page_range = {
        let heap_start = VirtAddr::new(HEAP_START as u64);
        let heap_end = heap_start + HEAP_SIZE - 1u64;
        let heap_start_page = Page::containing_address(heap_start);
        let heap_end_page = Page::containing_address(heap_end);
        Page::range_inclusive(heap_start_page, heap_end_page)
    };

    for page in page_range {
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(MapToError::FrameAllocationFailed)?;
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
        unsafe { mapper.map_to(page, frame, flags, frame_allocator)?.flush() };
    }

    unsafe {
        ALLOCATOR
            .lock()
            .init(HEAP_START as usize, HEAP_SIZE as usize);
    }

    Ok(())
}
