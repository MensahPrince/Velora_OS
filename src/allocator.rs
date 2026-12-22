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
        x86_64::instructions::interrupts::without_interrupts(|| {
            let mut heap = ALLOCATOR.lock();
            let mut got = heap.allocate_first_fit(layout);
            // Before it runs out, not only when it has: the frame allocator
            // can't be asked for more while it's what is allocating.
            if got.is_err() || heap.free() < LOW_WATER {
                grow(&mut heap, layout.size() + layout.align());
                if got.is_err() {
                    got = heap.allocate_first_fit(layout);
                }
            }
            got.map_or(core::ptr::null_mut(), |block| block.as_ptr())
        })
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
// That's what it starts with. It grows as it's used (`grow`), up to
// HEAP_MAX: a kernel stack for each of the scheduler's `MAX_THREADS` threads
// would fill 16 MiB alone.
pub const HEAP_SIZE: u64 = 16 * 1024 * 1024; // 16 MiB
/// The most it can grow to. No program may map anything in this range
/// (`memory::kernel_uses_region`), grown into yet or not.
pub const HEAP_MAX: u64 = 128 * 1024 * 1024;
/// It grows when less than this is free, by GROW_STEP or whatever is asked
/// for if that's more.
const LOW_WATER: usize = 2 * 1024 * 1024;
const GROW_STEP: usize = 2 * 1024 * 1024;

/// The kernel's own page table, once there's a heap.
static KERNEL_TABLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Give the heap at least `wanted` more bytes at its end, if there's memory
/// for it. Interrupts must be off. Not a problem if it can't be done: the
/// allocation that needed it fails, or a later one tries again.
fn grow(heap: &mut linked_list_allocator::Heap, wanted: usize) {
    use x86_64::structures::paging::{OffsetPageTable, PhysFrame};
    let table = KERNEL_TABLE.load(core::sync::atomic::Ordering::Relaxed);
    if table == 0 || !crate::memory::frames_available() {
        return;
    }
    let end = HEAP_START + HEAP_MAX;
    let top = heap.top() as u64;
    let size = (wanted.max(GROW_STEP) as u64).next_multiple_of(4096).min(end - top);
    let offset = crate::memory::physical_memory_offset();
    let table = PhysFrame::<Size4KiB>::containing_address(x86_64::PhysAddr::new(table));
    let mut mapper = unsafe {
        OffsetPageTable::new(&mut *(offset + table.start_address().as_u64()).as_mut_ptr(), offset)
    };
    let mut frames = crate::memory::GlobalFrameAllocator;
    let mut grown = 0;
    while grown < size {
        let Some(frame) = frames.allocate_frame() else { break };
        let page = Page::containing_address(VirtAddr::new(top + grown));
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
        match unsafe { mapper.map_to(page, frame, flags, &mut frames) } {
            Ok(flush) => flush.flush(),
            Err(_) => {
                use x86_64::structures::paging::FrameDeallocator;
                unsafe { frames.deallocate_frame(frame) };
                break;
            }
        }
        grown += 4096;
    }
    if grown > 0 {
        unsafe { heap.extend(grown as usize) };
    }
}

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
    let (table, _) = x86_64::registers::control::Cr3::read();
    KERNEL_TABLE.store(table.start_address().as_u64(), core::sync::atomic::Ordering::Relaxed);

    Ok(())
}
