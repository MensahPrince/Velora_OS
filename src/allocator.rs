// in src/allocator.rs


use linked_list_allocator::LockedHeap;

static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// Small blocks come in these sizes, 32 bytes to 4 KiB, each with a list of
/// free ones. `ALLOCATOR` looks through every hole there is for one that
/// fits, and thousands of small ones made that most of what the kernel did.
const CLASSES: usize = 8;
const SMALLEST: usize = 32;
/// How much is taken from `ALLOCATOR` at a time, to cut into small blocks.
/// It stays theirs, so there's as much of it as was ever in use at once.
const CHUNK: usize = 64 * 1024;

/// The free blocks of each size: the first one's address, where the next
/// one's is, and so on. 0 ends it.
struct SmallBlocks([usize; CLASSES]);

static SMALL: spin::Mutex<SmallBlocks> = spin::Mutex::new(SmallBlocks([0; CLASSES]));

/// Which size does for `layout`; `None` if it's too big. A block is aligned
/// to its own size.
fn class_of(layout: &core::alloc::Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(SMALLEST).next_power_of_two();
    let class = (size / SMALLEST).trailing_zeros() as usize;
    (class < CLASSES).then_some(class)
}

impl SmallBlocks {
    fn take(&mut self, class: usize) -> *mut u8 {
        if self.0[class] == 0 {
            let size = SMALLEST << class;
            // Just the one, if there's no room for more.
            for chunk in [CHUNK, size] {
                let start = allocate(core::alloc::Layout::from_size_align(chunk, size).unwrap()) as usize;
                if start != 0 {
                    for block in (start..start + chunk).step_by(size).rev() {
                        unsafe { self.give(class, block as *mut u8) };
                    }
                    break;
                }
            }
        }
        let block = self.0[class] as *mut usize;
        if !block.is_null() {
            self.0[class] = unsafe { block.read() };
        }
        block as *mut u8
    }

    /// Safety: `block` is one of that size, and nobody's.
    unsafe fn give(&mut self, class: usize, block: *mut u8) {
        unsafe { (block as *mut usize).write(self.0[class]) };
        self.0[class] = block as usize;
    }
}

/// Memory from `ALLOCATOR`, null if there's none. Interrupts must be off.
fn allocate(layout: core::alloc::Layout) -> *mut u8 {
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
}

/// The kernel heap, as the global allocator: `SMALL` and `ALLOCATOR` with
/// interrupts kept off while their locks are held. `scheduler::reap_zombie`
/// frees an exited thread's kernel stack from inside `schedule()`, which the
/// timer interrupt calls; if that interrupt landed while the interrupted
/// code was itself allocating or freeing, the handler would spin on the
/// heap's lock forever. (Same reasoning as `memory::GlobalFrameAllocator`.)
struct InterruptSafeHeap;

unsafe impl core::alloc::GlobalAlloc for InterruptSafeHeap {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        x86_64::instructions::interrupts::without_interrupts(|| match class_of(&layout) {
            Some(class) => SMALL.lock().take(class),
            None => allocate(layout),
        })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            match class_of(&layout) {
                Some(class) => SMALL.lock().give(class, ptr),
                None => ALLOCATOR.dealloc(ptr, layout),
            }
        })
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

#[test_case]
fn test_small_block_sizes() {
    let class = |size, align| class_of(&core::alloc::Layout::from_size_align(size, align).unwrap());
    assert_eq!((class(1, 1), class(32, 8), class(33, 8)), (Some(0), Some(0), Some(1)));
    assert_eq!((class(4096, 8), class(8, 4096), class(4097, 8)), (Some(7), Some(7), None));
}
