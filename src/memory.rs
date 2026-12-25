// ============================================================
// memory.rs
// Handles physical/virtual memory mapping for Velora_OS.
// ============================================================

use crate::error::Error;
use x86_64::{
    structures::paging::PageTable,
    VirtAddr,
};

// OffsetPageTable is a higher-level abstraction provided by the x86_64 crate.
// Instead of manually walking the 4-level page table ourselves, we hand it
// a pointer to the L4 table and the physical memory offset, and it handles
// all the traversal internally. This is the approach recommended once the
// manual walk (translate_addr_inner) has been understood.
use x86_64::structures::paging::OffsetPageTable;

/// Initialize a new OffsetPageTable.
///
/// Internally this calls `active_level_4_table` (now private) to get a
/// `&mut PageTable` reference, then wraps it in an `OffsetPageTable`.
/// The `OffsetPageTable` implements the `Translate` trait, which lets us
/// call `mapper.translate_addr(virt)` instead of doing the 4-level walk
/// ourselves.
///
/// # Safety
/// The caller must guarantee that the complete physical memory is mapped
/// to virtual memory at `physical_memory_offset`. Must only be called
/// once to avoid aliasing `&mut` references (undefined behaviour).
pub unsafe fn init(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    enable_no_execute();
    // Remember which L4 table is the kernel's own, so new address spaces
    // are always built from (and later freed against) it rather than
    // whichever table happens to be active at the time.
    KERNEL_L4_FRAME.store(
        x86_64::registers::control::Cr3::read().0.start_address().as_u64(),
        core::sync::atomic::Ordering::Relaxed,
    );
    unsafe {
        // Grab a mutable reference to the active L4 page table, then wrap
        // it. From this point on, `OffsetPageTable` owns the walk logic.
        let level_4_table = active_level_4_table(physical_memory_offset);
        OffsetPageTable::new(level_4_table, physical_memory_offset)
    }
}

/// Build a fresh `OffsetPageTable` view over the *currently active* L4
/// table, for a caller that doesn't already have its own long-lived mapper
/// on hand the way `kernel_main` does — `syscall::sys_spawn` is the one so
/// far: a syscall handler has no mapper of its own to reach for, just
/// whatever's active when it runs. Unlike `init`, which documents itself
/// as call-once, this is meant to be called any number of times: each call
/// just re-derives a view over whatever's active right now, the same way
/// `new_address_space` already does internally for its own "copy the
/// active table's shared entries" step.
///
/// # Safety
/// Same requirement as `init`: `physical_memory_offset` must be the value
/// the bootloader actually mapped physical memory at, and must be
/// currently active. Additionally — unlike `init` — the caller must accept
/// that this aliases whatever *other* mapper (e.g. `kernel_main`'s own
/// `mapper`, alive for that function's entire, unending lifetime) is also
/// live over the same active table; an accepted, pre-existing shortcut
/// this kernel already takes elsewhere (`new_address_space`'s own
/// re-derivation of the active table has the identical aliasing shape),
/// sound in practice only because nothing here holds onto the result
/// longer than one syscall's worth of straight-line code.
pub unsafe fn current_mapper(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    unsafe {
        let level_4_table = active_level_4_table(physical_memory_offset);
        OffsetPageTable::new(level_4_table, physical_memory_offset)
    }
}
// active_level_4_table is intentionally private — callers should go through
// `init()` and use the `OffsetPageTable` interface instead of holding a raw
// mutable reference to the L4 table.
unsafe fn active_level_4_table(physical_memory_offset: VirtAddr)
    -> &'static mut PageTable
{
    use x86_64::registers::control::Cr3;

    // CR3 always holds the physical address of the currently active L4 table.
    let (level_4_table_frame, _) = Cr3::read();

    // We can't dereference a physical address directly — convert it to the
    // corresponding virtual address using the offset the bootloader gave us.
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();

    // Safety: the caller guarantees the offset mapping is correct and that
    // this function is called only once (no aliasing).
    unsafe { &mut *page_table_ptr }
}

use x86_64::PhysAddr;

// ------------------------------------------------------------------
// Manual address translation (kept for reference / learning purposes)
// ------------------------------------------------------------------
// NOTE: In the current kernel we now use `OffsetPageTable::translate_addr`
// (via the `Translate` trait) instead of calling this directly. The manual
// implementation below is preserved so you can see exactly what the
// `OffsetPageTable` abstraction is doing under the hood.

/// Translates the given virtual address to the mapped physical address, or
/// `None` if the address is not mapped.
///
/// # Safety
/// The caller must guarantee that the complete physical memory is mapped
/// to virtual memory at `physical_memory_offset`. The caller must also
/// guarantee that no `OffsetPageTable` created via `memory::init` (or any
/// other live `&mut PageTable` over the same L4 table) is in use at the same
/// time: this function independently re-reads CR3 and re-derives page-table
/// references from scratch, so calling it while a mapper is alive creates
/// aliased references to the same page tables, which is undefined behaviour.
pub unsafe fn translate_addr(addr: VirtAddr, physical_memory_offset: VirtAddr)
    -> Option<PhysAddr>
{
    translate_addr_inner(addr, physical_memory_offset)
}

/// Private function that is called by `translate_addr`.
///
/// This function is safe to limit the scope of `unsafe` because Rust treats
/// the whole body of unsafe functions as an unsafe block. This function must
/// only be reachable through `unsafe fn` from outside of this module.
fn translate_addr_inner(addr: VirtAddr, physical_memory_offset: VirtAddr)
    -> Option<PhysAddr>
{
    use x86_64::structures::paging::page_table::FrameError;
    use x86_64::registers::control::Cr3;

    // read the active level 4 frame from the CR3 register
    let (level_4_table_frame, _) = Cr3::read();

    let table_indexes = [
        addr.p4_index(), addr.p3_index(), addr.p2_index(), addr.p1_index()
    ];
    let mut frame = level_4_table_frame;

    // traverse the multi-level page table
    for &index in &table_indexes {
        // convert the frame into a page table reference
        let virt = physical_memory_offset + frame.start_address().as_u64();
        let table_ptr: *const PageTable = virt.as_ptr();
        let table = unsafe {&*table_ptr};

        // read the page table entry and update `frame`
        let entry = &table[index];
        frame = match entry.frame() {
            Ok(frame) => frame,
            Err(FrameError::FrameNotPresent) => return None,
            Err(FrameError::HugeFrame) => panic!("huge pages not supported"),
        };
    }

    // calculate the physical address by adding the page offset
    Some(frame.start_address() + u64::from(addr.page_offset()))
}

// ------------------------------------------------------------------
// Validated access to a syscall caller's own memory
// ------------------------------------------------------------------
// `user_copy.rs`'s `copy_from_user`/`copy_to_user` are the only intended
// callers of `user_range_mapped` below: every syscall handler used to trust
// a ring-3-supplied pointer outright and let a bad one page-fault (and,
// since that fault has no course-correction beyond `panic!`, take the
// entire kernel down) — this is the "check the mapping first" alternative
// the doc comments on those old, unchecked accesses always said belonged
// here eventually.

/// Whether every page in `[addr, addr + len)` is mapped `PRESENT |
/// USER_ACCESSIBLE` (and, if `need_write`, also `WRITABLE`) — checked at
/// *every* level of the walk (L4 through L1), matching how the CPU itself
/// evaluates access permissions: a page is only reachable from CPL 3 if
/// every table entry on the path to it (not just the final one) carries
/// the U/S bit, and a write is only allowed if every entry on the path
/// carries R/W. In practice every mapping this kernel ever builds
/// (`Mapper::map_to`'s default `parent_table_flags`) already propagates the
/// same flags to every level, so checking only the leaf would happen to
/// agree here — but checking the whole path is what's actually correct,
/// rather than relying on that always continuing to hold.
///
/// Reads the *currently active* L4 table via `CR3` — the right table for a
/// syscall handler to check: `int 0x80` never switches CR3, so "active"
/// already means "the calling thread's own table," isolated or not.
///
/// `len == 0` is trivially `true` (nothing to check). An `addr`/`len`
/// combination that would overflow past the top of the address space is
/// `false` — callers still need to reject the "obviously nonsensical"
/// cases themselves (a null `addr`, an implausibly large `len`) before
/// this is worth calling at all.
pub fn user_range_mapped(
    physical_memory_offset: VirtAddr,
    addr: VirtAddr,
    len: usize,
    need_write: bool,
) -> Filled {
    if len == 0 {
        return Filled::Yes;
    }
    let Some(last_byte) = addr.as_u64().checked_add(len as u64 - 1) else {
        return Filled::No;
    };

    let first_page = Page::<Size4KiB>::containing_address(addr);
    let last_page = Page::<Size4KiB>::containing_address(VirtAddr::new(last_byte));

    let mut page = first_page;
    loop {
        let there = page_accessible(physical_memory_offset, page.start_address(), need_write);
        if there != Filled::Yes || page == last_page {
            return there;
        }
        page += 1;
    }
}

/// The single-page building block `user_range_mapped` calls once per page
/// in its range: walk the active page table for `addr`, requiring
/// `PRESENT | USER_ACCESSIBLE` (and, if `need_write`, `WRITABLE`) at every
/// level. A huge-page leaf (never produced by this kernel's own mapping
/// code, which only ever maps `Size4KiB` pages) is treated as
/// inaccessible rather than guessed at, the same conservative choice
/// `translate_addr_inner` makes by panicking on one instead of pretending
/// to understand it.
fn page_accessible(physical_memory_offset: VirtAddr, addr: VirtAddr, need_write: bool) -> Filled {
    use x86_64::registers::control::Cr3;
    use x86_64::structures::paging::PageTableFlags;
    use x86_64::structures::paging::page_table::FrameError;

    let mut required = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if need_write {
        required |= PageTableFlags::WRITABLE;
    }

    let (level_4_table_frame, _) = Cr3::read();
    let table_indexes = [addr.p4_index(), addr.p3_index(), addr.p2_index(), addr.p1_index()];
    let mut frame = level_4_table_frame;

    for (level, &index) in table_indexes.iter().enumerate() {
        let virt = physical_memory_offset + frame.start_address().as_u64();
        let table: &PageTable = unsafe { &*virt.as_ptr::<PageTable>() };
        let entry = &table[index];

        if !entry.flags().contains(PageTableFlags::PRESENT) {
            // A page of BSS not touched yet: give it its frame; below the
            // stack's lowest page: grow it; one of a file: read it; as a
            // fault would.
            if !populate_zero_fill(addr) && !populate_stack_page(addr) {
                let filled = populate_file_page(addr);
                if filled != Filled::Yes {
                    return filled;
                }
            }
            return page_accessible(physical_memory_offset, addr, need_write);
        }
        if !entry.flags().contains(required) {
            // A copy-on-write page isn't writable until it's copied: do
            // that now, before the kernel writes to it.
            let cow = level == 3 && need_write && entry.flags().contains(COPY_ON_WRITE | (required - PageTableFlags::WRITABLE));
            return if cow && resolve_copy_on_write(addr) { Filled::Yes } else { Filled::No };
        }

        frame = match entry.frame() {
            Ok(frame) => frame,
            Err(FrameError::FrameNotPresent) => return Filled::No,
            Err(FrameError::HugeFrame) => return Filled::No,
        };
    }

    Filled::Yes
}

use x86_64:: structures::paging::{
    Page, PhysFrame, Mapper, Size4KiB, FrameAllocator
};

/// A FrameAllocator that always returns `None`.
pub struct EmptyFrameAllocator;

unsafe impl FrameAllocator<Size4KiB> for EmptyFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        None
    }
}

/// Creates an example mapping for the given page to frame `0xb8000`.
pub fn create_example_mapping(
    page: Page,
    mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) {
    use x86_64::structures::paging::PageTableFlags as Flags;

    let frame = PhysFrame::containing_address(PhysAddr::new(0xb8000));
    let flags = Flags::PRESENT | Flags::WRITABLE;

    let map_to_result = unsafe {
        // FIXME: this is not safe, we do it only for testing
        mapper.map_to(page, frame, flags, frame_allocator)
    };
    map_to_result.expect("map_to failed").flush();
}

// in src/memory.rs

use bootloader::bootinfo::MemoryMap;

use bootloader::bootinfo::MemoryRegionType;

use alloc::vec::Vec;
use spin::Mutex;
use x86_64::structures::paging::FrameDeallocator;
use x86_64::structures::paging::page_table::PageTableEntry;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// A FrameAllocator that returns usable frames from the bootloader's memory
/// map, and can also take previously allocated frames back for reuse.
///
/// "Fresh" frames (never handed out before) come from `memory_map`, tracked
/// by `region_index`/`next_frame_addr` — a cursor that's simply advanced on
/// each allocation, rather than an iterator chain re-derived from scratch:
/// an earlier version did the latter (`.nth(next)` on every call), which
/// re-walked everything from the start each time — O(n) per call, O(n^2)
/// overall for n frames. A concrete cursor (rather than a stored `impl
/// Iterator`) is also what makes this type nameable in a `static`, which is
/// what lets `deallocate_frame` (reached from the scheduler's thread-exit
/// path, not just boot-time setup) share the same allocator state as
/// `allocate_frame` — see `FRAME_ALLOCATOR` below.
///
/// Freed frames go on `free_list` and are handed out again, most-recently-
/// freed first, before any fresh frame is ever touched. `free_list` starts
/// as `None` rather than `Vec::new()`: this allocator hands out the very
/// frames used to build the heap itself (`allocator::init_heap`, called
/// before the heap exists), so nothing on the fresh-allocation path may
/// itself allocate — the `Vec` is only created on the first *deallocation*,
/// by which point the heap is long since up.
pub struct BootInfoFrameAllocator {
    memory_map: &'static MemoryMap,
    /// Index into `memory_map` of the region fresh frames are currently
    /// being handed out from.
    region_index: usize,
    /// The next not-yet-handed-out frame address within that region.
    /// Meaningless once `region_index` runs off the end of `memory_map`
    /// (nothing usable left).
    next_frame_addr: u64,
    free_list: Option<Vec<PhysFrame>>,
}

impl BootInfoFrameAllocator {
    /// Create a FrameAllocator from the passed memory map.
    ///
    /// This function is unsafe because the caller must guarantee that the passed
    /// memory map is valid. The main requirement is that all frames that are marked
    /// as `USABLE` in it are really unused.
    pub unsafe fn init(memory_map: &'static MemoryMap) -> Self {
        let mut allocator = BootInfoFrameAllocator {
            memory_map,
            region_index: 0,
            next_frame_addr: 0,
            free_list: None,
        };
        allocator.skip_to_next_usable_region();
        allocator
    }

    /// Advance `region_index` (and prime `next_frame_addr`) to the next
    /// region in `memory_map`, starting from wherever it already is, that's
    /// actually `Usable` — called once at `init`, and again every time
    /// `allocate_frame` walks off the end of the region it was drawing
    /// from.
    fn skip_to_next_usable_region(&mut self) {
        while self.region_index < self.memory_map.len() {
            let region = &self.memory_map[self.region_index];
            if region.region_type == MemoryRegionType::Usable
                && region.range.start_addr() < region.range.end_addr()
            {
                self.next_frame_addr = region.range.start_addr();
                return;
            }
            self.region_index += 1;
        }
    }
}

unsafe impl FrameAllocator<Size4KiB> for BootInfoFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        if let Some(frame) = self.free_list.as_mut().and_then(Vec::pop) {
            return Some(frame);
        }

        if self.region_index >= self.memory_map.len() {
            return None;
        }

        let frame = PhysFrame::containing_address(PhysAddr::new(self.next_frame_addr));
        self.next_frame_addr += 4096;
        if self.next_frame_addr >= self.memory_map[self.region_index].range.end_addr() {
            self.region_index += 1;
            self.skip_to_next_usable_region();
        }
        Some(frame)
    }
}

impl BootInfoFrameAllocator {
    /// `count` physically contiguous frames, for a device that reads
    /// memory by physical address (a virtio queue). They come from the
    /// part of memory never handed out yet; frames skipped at the end of
    /// a region too small for them go on the free list.
    fn allocate_contiguous(&mut self, count: u64) -> Option<PhysFrame> {
        while self.region_index < self.memory_map.len() {
            let end = self.memory_map[self.region_index].range.end_addr();
            let start = self.next_frame_addr;
            if start + count * 4096 <= end {
                self.next_frame_addr += count * 4096;
                if self.next_frame_addr >= end {
                    self.region_index += 1;
                    self.skip_to_next_usable_region();
                }
                return Some(PhysFrame::containing_address(PhysAddr::new(start)));
            }
            let free_list = self.free_list.get_or_insert_with(Vec::new);
            let mut addr = start;
            while addr < end {
                free_list.push(PhysFrame::containing_address(PhysAddr::new(addr)));
                addr += 4096;
            }
            self.region_index += 1;
            self.skip_to_next_usable_region();
        }
        None
    }
}

/// Whether frames can be asked for now: there's an allocator, and it isn't
/// what's running (its free list is on the heap, so it can be what needs
/// the heap to grow). Interrupts must be off for the answer to last.
pub fn frames_available() -> bool {
    FRAME_ALLOCATOR.try_lock().is_some_and(|allocator| allocator.is_some())
}

/// `count` physically contiguous frames (see `allocate_contiguous`), the
/// first of them returned. They're never freed.
pub fn allocate_contiguous(count: u64) -> Option<PhysFrame> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        FRAME_ALLOCATOR.lock().as_mut().expect("memory::init_frame_allocator was never called").allocate_contiguous(count)
    })
}

impl FrameDeallocator<Size4KiB> for BootInfoFrameAllocator {
    unsafe fn deallocate_frame(&mut self, frame: PhysFrame) {
        // A frame still mapped copy-on-write by another address space
        // just loses this one's reference (see `SHARES`).
        if !unshare_frame(frame) {
            return;
        }
        self.free_list.get_or_insert_with(Vec::new).push(frame);
    }
}

/// The kernel's one and only physical-frame allocator, shared by every
/// piece of code that maps or unmaps memory — set up once in `kernel_main`
/// (`init_frame_allocator`) and reached from then on only through the
/// zero-sized `GlobalFrameAllocator` handle below.
///
/// Unlike `SCHEDULER` (src/scheduler/mod.rs), which was already a global
/// out of necessity (the timer ISR has to reach it from anywhere), this one
/// is global by choice: frames allocated for one isolated address space
/// (`elf::load`, boot-time demos) must be freed through the *same*
/// allocator state later, from `scheduler::reap_zombie`, which has no
/// relationship to whichever stack frame originally called `elf::load`. A
/// plain local variable threaded through every call site (as `kernel_main`
/// still does for the `OffsetPageTable` mapper) can't be reached from
/// there.
impl BootInfoFrameAllocator {
    /// (total, free) usable physical memory in bytes: everything the
    /// memory map called usable, and of that, what's never been handed out
    /// plus what's been freed back.
    fn stats(&self) -> (u64, u64) {
        let usable = || {
            self.memory_map
                .iter()
                .enumerate()
                .filter(|(_, r)| r.region_type == MemoryRegionType::Usable)
        };
        let total = usable().map(|(_, r)| r.range.end_addr() - r.range.start_addr()).sum();
        let untouched: u64 = usable()
            .filter(|(i, _)| *i >= self.region_index)
            .map(|(i, r)| {
                let start = if i == self.region_index { self.next_frame_addr } else { r.range.start_addr() };
                r.range.end_addr().saturating_sub(start)
            })
            .sum();
        let freed = self.free_list.as_ref().map_or(0, |list| list.len() as u64 * 4096);
        (total, untouched + freed)
    }
}

static FRAME_ALLOCATOR: Mutex<Option<BootInfoFrameAllocator>> = Mutex::new(None);

/// (total, free) usable physical memory in bytes, for `sysinfo`.
pub fn memory_stats() -> (u64, u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        FRAME_ALLOCATOR.lock().as_ref().map_or((0, 0), BootInfoFrameAllocator::stats)
    })
}

/// Install the global frame allocator. Must be called exactly once, during
/// boot, before anything calls `GlobalFrameAllocator` or `allocate_frame`/
/// `deallocate_frame` on it.
///
/// # Safety
/// Same requirement as `BootInfoFrameAllocator::init`: every frame marked
/// `Usable` in `memory_map` must really be unused.
pub unsafe fn init_frame_allocator(memory_map: &'static MemoryMap) {
    // The BIOS loader leaves nothing usable below 640 KiB, but its own code
    // is there, and that's done with.
    if let Some(loader) = memory_map.iter().find(|region| {
        region.region_type == MemoryRegionType::Bootloader
            && region.range.start_addr() != 0
            && region.range.start_addr() + 2 * 4096 <= region.range.end_addr().min(0xA0000)
    }) {
        set_low_pages(loader.range.start_addr());
    }
    *FRAME_ALLOCATOR.lock() = Some(unsafe { BootInfoFrameAllocator::init(memory_map) });
}

/// The physical address of two pages below 640 KiB, or 0.
static LOW_PAGES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Two pages next to each other below 640 KiB that nothing else uses, if
/// there are any: other cores start in them (src/cores.rs).
pub fn low_pages() -> Option<u64> {
    Some(LOW_PAGES.load(Ordering::Relaxed)).filter(|address| *address != 0)
}

pub fn set_low_pages(address: u64) {
    LOW_PAGES.store(address, Ordering::Relaxed);
}

/// Whether the kernel's table has the page at physical address `page` at
/// that same address too, as code.
pub fn runs_in_place(page: u64) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    use x86_64::structures::paging::mapper::{MappedFrame, Translate, TranslateResult};
    let offset = physical_memory_offset();
    let table = unsafe { &mut *(offset + kernel_l4_frame().start_address().as_u64()).as_mut_ptr() };
    match unsafe { OffsetPageTable::new(table, offset) }.translate(VirtAddr::new(page)) {
        TranslateResult::Mapped { frame, offset, flags } => {
            let start = match frame {
                MappedFrame::Size4KiB(frame) => frame.start_address(),
                MappedFrame::Size2MiB(frame) => frame.start_address(),
                MappedFrame::Size1GiB(frame) => frame.start_address(),
            };
            start.as_u64() + offset == page && !flags.contains(PageTableFlags::NO_EXECUTE)
        }
        _ => false,
    }
}

/// A zero-sized handle onto the global frame allocator — implements
/// `FrameAllocator`/`FrameDeallocator` itself by locking `FRAME_ALLOCATOR`
/// for the duration of each call, so it can be passed anywhere an `impl
/// FrameAllocator<Size4KiB>` is expected (every existing call site in
/// `main.rs`/`userspace.rs`/`elf.rs` already takes one generically) without
/// those call sites needing to know the allocator behind it is global now.
pub struct GlobalFrameAllocator;

unsafe impl FrameAllocator<Size4KiB> for GlobalFrameAllocator {
    // Interrupts stay off while the lock is held, here and in
    // `deallocate_frame`: `scheduler::reap_zombie` frees an exited
    // process's frames from inside `schedule()`, which the timer interrupt
    // calls. If that interrupt landed while the interrupted code held this
    // lock, it would spin on it forever with interrupts off. That
    // occasionally froze boot partway through the address-space self-check.
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        x86_64::instructions::interrupts::without_interrupts(|| {
            FRAME_ALLOCATOR
                .lock()
                .as_mut()
                .expect("memory::init_frame_allocator was never called")
                .allocate_frame()
        })
    }
}

impl FrameDeallocator<Size4KiB> for GlobalFrameAllocator {
    unsafe fn deallocate_frame(&mut self, frame: PhysFrame) {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            FRAME_ALLOCATOR
                .lock()
                .as_mut()
                .expect("memory::init_frame_allocator was never called")
                .deallocate_frame(frame)
        })
    }
}

/// Where each process's memory of no particular address (`mmap`) starts:
/// well above any program and its heap, well below its stack (see
/// src/elf.rs's layout).
pub const MMAP_BASE: u64 = 0x0000_6000_0000_0000;
pub const MMAP_LIMIT: u64 = 0x0000_7000_0000_0000;

/// The offset the bootloader maps all of physical memory at — set once
/// during boot (`set_physical_memory_offset`) alongside `memory::init`, and
/// read back later by `scheduler::reap_zombie`, which needs it to walk (and
/// free) an exited isolated thread's page tables but, unlike `kernel_main`,
/// has no local variable holding it.
static PHYSICAL_MEMORY_OFFSET: Mutex<Option<VirtAddr>> = Mutex::new(None);

pub fn set_physical_memory_offset(offset: VirtAddr) {
    *PHYSICAL_MEMORY_OFFSET.lock() = Some(offset);
}

/// Where a device's memory, `size` bytes at physical address `phys`, is
/// reached: in the map of physical memory, which every address space has.
/// None if that doesn't reach so far up. (The processor knows by itself,
/// from what the firmware set up, not to cache such addresses.)
pub fn device_memory(phys: u64, size: u64) -> Option<u64> {
    use x86_64::structures::paging::{OffsetPageTable, Translate};
    let offset = physical_memory_offset();
    let table = unsafe { &mut *(offset + kernel_l4_frame().start_address().as_u64()).as_mut_ptr() };
    let mapper = unsafe { OffsetPageTable::new(table, offset) };
    let start = offset.as_u64() + phys;
    (0..size.div_ceil(4096))
        .all(|page| mapper.translate_addr(VirtAddr::new(start + page * 4096)).is_some())
        .then_some(start)
}

/// Like `device_memory`, for the registers a PCI device was given a place
/// for: firmware can put them far above all memory, where the map doesn't
/// reach, so what's missing is added. None if it's too far up even so.
pub fn map_registers(phys: u64, size: u64) -> Option<u64> {
    use x86_64::structures::paging::{Mapper, OffsetPageTable, Page, PageTableFlags, Translate};
    let offset = physical_memory_offset();
    let end = phys.checked_add(size.max(1))? - 1;
    // Address spaces share the map through one entry of their top table: in
    // that, what's added here is in all of them.
    let window = offset.as_u64() >> 39;
    if (offset.as_u64().checked_add(end)?) >> 39 != window {
        return None;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let table = unsafe { &mut *(offset + kernel_l4_frame().start_address().as_u64()).as_mut_ptr() };
        let mut mapper = unsafe { OffsetPageTable::new(table, offset) };
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_CACHE | PageTableFlags::WRITE_THROUGH | no_execute();
        for at in (phys & !0xFFF..=end).step_by(4096) {
            if mapper.translate_addr(offset + at).is_some() {
                continue;
            }
            let page = Page::<Size4KiB>::containing_address(offset + at);
            let frame = PhysFrame::containing_address(PhysAddr::new(at));
            unsafe { mapper.map_to(page, frame, flags, &mut GlobalFrameAllocator) }.ok()?.flush();
        }
        Some(offset.as_u64() + phys)
    })
}

/// Whether there's anything at `address`, for the kernel's own table: for
/// the panic handler, so it takes no locks.
pub fn is_mapped(address: u64) -> bool {
    use x86_64::structures::paging::{OffsetPageTable, Translate};
    let Some(offset) = PHYSICAL_MEMORY_OFFSET.try_lock().and_then(|offset| *offset) else { return false };
    let (frame, _) = x86_64::registers::control::Cr3::read();
    let table = unsafe { &mut *(offset + frame.start_address().as_u64()).as_mut_ptr() };
    unsafe { OffsetPageTable::new(table, offset) }.translate_addr(VirtAddr::new(address)).is_some()
}

/// Have the processor gather writes to a device's memory, `size` bytes at
/// physical address `phys`, and send many at once ("write-combining"): right
/// for a screen's pixels, and wrong for registers. In the map of physical
/// memory, whose tables every address space shares.
pub fn set_write_combining(phys: u64, size: u64) {
    use x86_64::registers::model_specific::Msr;
    use x86_64::structures::paging::PageTableFlags;
    // What a page-table entry's caching bits mean: entry 1 of this table is
    // for write-through (PWT) alone, which nothing here uses, so it can mean
    // write-combining (1) instead. Linux sets it the same way.
    const IA32_PAT: u32 = 0x277;
    const ENTRY_1: u64 = 0xFF << 8;
    unsafe {
        let mut pat = Msr::new(IA32_PAT);
        let value = pat.read();
        pat.write(value & !ENTRY_1 | 1 << 8);
    }
    let offset = physical_memory_offset();
    let mut at = phys;
    while at < phys + size {
        let address = offset + at;
        let mut table = kernel_l4_frame().start_address().as_u64();
        let indexes = [address.p4_index(), address.p3_index(), address.p2_index(), address.p1_index()];
        // How much an entry maps at each level.
        for (index, reach) in indexes.into_iter().zip([1u64 << 39, 1 << 30, 1 << 21, 1 << 12]) {
            let entry = unsafe { &mut (&mut *(offset + table).as_mut_ptr::<PageTable>())[index] };
            let flags = entry.flags();
            if !flags.contains(PageTableFlags::PRESENT) {
                return; // not mapped: nothing to do
            }
            if reach == 1 << 12 || flags.contains(PageTableFlags::HUGE_PAGE) {
                entry.set_flags(flags | PageTableFlags::WRITE_THROUGH);
                x86_64::instructions::tlb::flush(address);
                at = (at / reach + 1) * reach;
                break;
            }
            table = entry.addr().as_u64();
        }
    }
    // Nothing of it may stay in the caches the old way.
    unsafe { core::arch::asm!("wbinvd", options(nostack, preserves_flags)) };
}

pub fn physical_memory_offset() -> VirtAddr {
    // Interrupts off while locked, as for the frame allocator: this is
    // also read during process cleanup from the timer interrupt.
    x86_64::instructions::interrupts::without_interrupts(|| {
        PHYSICAL_MEMORY_OFFSET
            .lock()
            .expect("memory::set_physical_memory_offset was never called")
    })
}

// ------------------------------------------------------------------
// Separate address spaces (real process isolation)
// ------------------------------------------------------------------

/// Physical address of the kernel's own L4 table, recorded once by `init`.
static KERNEL_L4_FRAME: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn kernel_l4_frame() -> PhysFrame {
    PhysFrame::containing_address(PhysAddr::new(
        KERNEL_L4_FRAME.load(core::sync::atomic::Ordering::Relaxed),
    ))
}

/// Make `entry` point at a private copy of the table it currently points
/// at: allocate a frame, copy all 512 entries across, and repoint `entry`
/// there. Everything the copied entries point at is still shared; only
/// this one level becomes private. Returns the copy, or `None` (leaving
/// `entry` alone) if it isn't a present pointer to a table at all.
///
/// The entry also gains USER_ACCESSIBLE and WRITABLE, so user pages can be
/// mapped underneath it. That exposes nothing of the kernel's: the CPU
/// checks those bits at every level of the walk, and the kernel's own leaf
/// entries still lack USER_ACCESSIBLE.
unsafe fn privatize_table(
    entry: &mut x86_64::structures::paging::page_table::PageTableEntry,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Option<&'static mut PageTable> {
    use x86_64::structures::paging::PageTableFlags;

    let flags = entry.flags();
    if !flags.contains(PageTableFlags::PRESENT) || flags.contains(PageTableFlags::HUGE_PAGE) {
        return None;
    }
    let shared = unsafe { table_at(entry.frame().ok()?, physical_memory_offset) };
    let copy_frame = frame_allocator
        .allocate_frame()
        .expect("no physical frames left for a private page-table copy");
    let copy = unsafe { table_at(copy_frame, physical_memory_offset) };
    for (dst, src) in copy.iter_mut().zip(shared.iter()) {
        *dst = src.clone();
    }
    entry.set_addr(
        copy_frame.start_address(),
        flags | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::WRITABLE,
    );
    Some(copy)
}

/// Build a fresh, mostly-empty top-level (L4) page table for an isolated
/// address space, and return both the physical frame holding it (to load
/// into CR3 later, when actually running something under it) and an
/// `OffsetPageTable` that can map pages into it *right now*, without ever
/// switching CR3.
///
/// That last part works because every address space this kernel creates
/// shares the exact same `physical_memory_offset` window over physical
/// RAM — so a frame belonging to the *new* table can still be reached
/// through the alias that's already active under the *current* one.
///
/// Three entries are copied in from the kernel's own L4 table before
/// anything else touches the new one: the one covering the kernel's image,
/// the one covering low memory (identity-mapped regions like the VGA
/// buffer) and the one covering the physical-memory-offset window itself
/// (`OffsetPageTable` needs that mapping present in whichever table
/// is active in order to walk into it at all). Everything else — the
/// heap, every existing demo mapping — is deliberately left out: that's
/// what makes this a genuinely separate address space rather than just a
/// relabeled view of the same one. A process built on top of this can
/// only see what's explicitly mapped into it afterward.
///
/// Low memory is shared one level more carefully than the offset window:
/// the L3 table under L4 entry 0, and the L2 table for its first GiB, are
/// private copies (`privatize_table`). Ordinary Linux executables load at
/// 0x400000, inside that first GiB. Without the copies, mapping such a program would write its
/// pages into the kernel's own tables, and from there into every other
/// address space too. With them, the kernel's mappings are still all
/// there (the copies point at the same lower-level tables), but a new
/// mapping lands only in this address space. `elf::load` still refuses
/// any 2 MiB region the kernel itself already uses (`kernel_uses_region`).
///
/// # Safety
/// `physical_memory_offset` must be the same value passed to `memory::init`
/// (i.e. the whole of physical memory must really be mapped there), and
/// must currently be active (this reads the *active* L4 table via CR3).
pub unsafe fn new_address_space(
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> (PhysFrame, OffsetPageTable<'static>) {
    let new_l4_frame = frame_allocator
        .allocate_frame()
        .expect("no physical frames left for a new address space's L4 table");

    let new_l4_virt = physical_memory_offset + new_l4_frame.start_address().as_u64();
    let new_l4_ptr: *mut PageTable = new_l4_virt.as_mut_ptr();

    let new_l4_table: &'static mut PageTable = unsafe {
        new_l4_ptr.write(PageTable::new());
        &mut *new_l4_ptr
    };

    let kernel_l4_table = unsafe { table_at(kernel_l4_frame(), physical_memory_offset) };

    // Index 0: low memory, with private copies of
    // the two levels below it that user programs map into (see above).
    new_l4_table[0] = kernel_l4_table[0].clone();
    if let Some(l3) = unsafe { privatize_table(&mut new_l4_table[0], physical_memory_offset, frame_allocator) } {
        unsafe { privatize_table(&mut l3[0], physical_memory_offset, frame_allocator) };
    }
    // Whichever single entry covers physical_memory_offset. One L4 entry
    // spans 512 GiB, far more RAM than this kernel is ever run with, so
    // the offset window fitting inside just one entry is a safe
    // assumption here (rather than something to compute precisely from
    // the actual installed RAM).
    let offset_p4_index = usize::from(physical_memory_offset.p4_index());
    new_l4_table[offset_p4_index] = kernel_l4_table[offset_p4_index].clone();

    let image = kernel_image_index();
    new_l4_table[image] = kernel_l4_table[image].clone();

    let mapper = unsafe { OffsetPageTable::new(new_l4_table, physical_memory_offset) };
    (new_l4_frame, mapper)
}

/// Which L4 entry the kernel's image is under: the last one, from
/// 0xFFFFFFFF80000000 on (.cargo/config.toml has the address), far from
/// anything a program may use.
fn kernel_image_index() -> usize {
    usize::from(VirtAddr::from_ptr(&FRAME_ALLOCATOR as *const _).p4_index())
}

/// The addresses under the L4 entry that has the map of all physical memory.
fn window(physical_memory_offset: VirtAddr) -> core::ops::Range<u64> {
    let start = physical_memory_offset.as_u64() & !((1 << 39) - 1);
    start..start.saturating_add(1 << 39)
}

/// Whether the kernel's own page tables map anything in the 2 MiB region
/// containing `addr`, so a program may not map there. In low memory (L4
/// entry 0, which every process shares with the kernel) a user mapping
/// would go into one of the kernel's own L1 tables, which every address
/// space shares. Elsewhere it's the kernel's own address range: the heap
/// (`allocator::HEAP_START`), parts of which each address space maps for
/// its threads' kernel stacks, and the physical-memory window. A program
/// mapping over the heap range would make mapping a new thread's kernel
/// stack there fail (a kernel panic on `fork`), and would turn a stray
/// heap access under its page table into a read of its own memory. All 512 GiB
/// of the window's L4 entry count, as every address space has the same tables
/// under it, not only as much as there's memory.
pub fn kernel_uses_region(addr: u64, physical_memory_offset: VirtAddr) -> bool {
    use x86_64::structures::paging::PageTableFlags;

    // All the heap may grow into, not only what it has.
    if (crate::allocator::HEAP_START & !0x1F_FFFF..crate::allocator::HEAP_START + crate::allocator::HEAP_MAX).contains(&addr) {
        return true;
    }
    if window(physical_memory_offset).contains(&addr) {
        return true;
    }
    let mut table = unsafe { table_at(kernel_l4_frame(), physical_memory_offset) };
    for shift in [39u32, 30, 21] {
        let entry = &table[((addr >> shift) & 0x1FF) as usize];
        let flags = entry.flags();
        if !flags.contains(PageTableFlags::PRESENT) {
            return false;
        }
        if shift == 21 || flags.contains(PageTableFlags::HUGE_PAGE) {
            return true;
        }
        table = match entry.frame() {
            Ok(frame) => unsafe { table_at(frame, physical_memory_offset) },
            Err(_) => return true,
        };
    }
    true
}

/// Map `count` fresh, zeroed, user-writable pages starting at page-aligned
/// `start` into the address space rooted at `l4_frame` — for growing a
/// process's heap (`brk`) or handing it anonymous memory (`mmap`), see
/// src/personality/linux/mod.rs. All or nothing: if any page can't be mapped (already
/// mapped, in a region the kernel uses, out of memory), the ones already
/// mapped are undone and this returns false.
///
/// The kernel's own page table must be active: the frame allocator keeps
/// its state on the kernel heap.
/// The pages can't be executed (`no_execute`).
pub fn map_user_pages(l4_frame: PhysFrame, start: u64, count: u64, physical_memory_offset: VirtAddr) -> bool {
    map_user_pages_with(l4_frame, start, count, physical_memory_offset, no_execute())
}

/// `map_user_pages`, with `extra` added to every page's flags
/// (`SHARED_MAPPING`, for shared anonymous memory; `no_execute()` unless
/// the program asked for executable memory).
pub fn map_user_pages_with(
    l4_frame: PhysFrame,
    start: u64,
    count: u64,
    physical_memory_offset: VirtAddr,
    extra: x86_64::structures::paging::PageTableFlags,
) -> bool {
    use x86_64::structures::paging::{Mapper, Page, PageTableFlags};

    let mut mapper = unsafe { OffsetPageTable::new(table_at(l4_frame, physical_memory_offset), physical_memory_offset) };
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE | extra;
    for i in 0..count {
        let addr = start + i * 4096;
        let mapped = x86_64::instructions::interrupts::without_interrupts(|| {
            let page = Page::<Size4KiB>::from_start_address(VirtAddr::try_new(addr).ok()?).ok()?;
            if kernel_uses_region(addr, physical_memory_offset) || mapper.translate_page(page).is_ok() {
                return None;
            }
            let frame = GlobalFrameAllocator.allocate_frame()?;
            let dst = (physical_memory_offset + frame.start_address().as_u64()).as_mut_ptr::<u8>();
            unsafe { core::ptr::write_bytes(dst, 0, 4096) };
            // `ignore`: this table is the caller's, not the active one, and
            // the switch back to it reloads CR3, which flushes the TLB.
            unsafe { mapper.map_to(page, frame, flags, &mut GlobalFrameAllocator).ok()?.ignore() };
            Some(())
        });
        if mapped.is_none() {
            unmap_user_pages(l4_frame, start, i, physical_memory_offset);
            return false;
        }
    }
    true
}

/// Map `frame`, which someone else owns (a page-cache page: see
/// src/cache.rs), at page-aligned `addr` in the address space rooted at
/// `l4_frame`, with `flags` plus PRESENT and USER_ACCESSIBLE. The caller
/// must already have counted this mapping as one more sharer
/// (`share_frame`), so that unmapping it later just drops that share.
/// False if `addr` is already mapped or the kernel uses it; then nothing
/// is mapped and the share is still the caller's to give back.
///
/// The kernel's own page table must be active, as for `map_user_pages`.
pub fn map_user_frame(
    l4_frame: PhysFrame,
    addr: u64,
    frame: PhysFrame,
    flags: x86_64::structures::paging::PageTableFlags,
    physical_memory_offset: VirtAddr,
) -> bool {
    use x86_64::structures::paging::{Mapper, Page, PageTableFlags};

    let mut mapper = unsafe { OffsetPageTable::new(table_at(l4_frame, physical_memory_offset), physical_memory_offset) };
    let Ok(virt) = VirtAddr::try_new(addr) else { return false };
    let Ok(page) = Page::<Size4KiB>::from_start_address(virt) else { return false };
    if kernel_uses_region(addr, physical_memory_offset) || mapper.translate_page(page).is_ok() {
        return false;
    }
    let flags = flags | PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    match map_whole(&mut mapper, page, frame, flags) {
        Ok(flush) => {
            flush.ignore();
            true
        }
        Err(_) => false,
    }
}

/// Map a page into a program's address space that may be in use. A table
/// made on the way is linked in before it's cleared, so nothing may come in
/// between: `count_user_pages`, for another process, would follow what was
/// in that memory before.
fn map_whole(
    mapper: &mut OffsetPageTable,
    page: x86_64::structures::paging::Page<Size4KiB>,
    frame: PhysFrame,
    flags: x86_64::structures::paging::PageTableFlags,
) -> Result<x86_64::structures::paging::mapper::MapperFlush<Size4KiB>, x86_64::structures::paging::mapper::MapToError<Size4KiB>> {
    use x86_64::structures::paging::Mapper;
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        mapper.map_to_with_table_flags(page, frame, flags, user_table_flags(), &mut GlobalFrameAllocator)
    })
}

/// Unmap the pages covering `range` from the address space rooted at
/// `l4_frame` without freeing their frames, which belong to someone else:
/// an exited thread's kernel stack (heap memory), mapped into an address
/// space other threads of its process still use. The page tables stay;
/// they go with the address space. Touches nothing but page tables, so
/// it's safe from the timer interrupt.
pub fn unmap_borrowed(l4_frame: PhysFrame, range: core::ops::Range<u64>, physical_memory_offset: VirtAddr) {
    use x86_64::structures::paging::{Mapper, Page};

    let mut mapper = unsafe { OffsetPageTable::new(table_at(l4_frame, physical_memory_offset), physical_memory_offset) };
    let mut addr = range.start & !0xfff;
    while addr < range.end {
        if let Ok(virt) = VirtAddr::try_new(addr) {
            if let Ok((_, flush)) = mapper.unmap(Page::<Size4KiB>::containing_address(virt)) {
                flush.flush();
            }
        }
        addr += 4096;
    }
}

/// Unmap the program's pages (`programs_entry`) among the `count` pages
/// from page-aligned `start` in the address space rooted at `l4_frame`,
/// free their frames (for a shared frame, a page-cache page included,
/// that just drops this mapping's share), and free the page tables that
/// leaves empty (`prune_empty_tables`). The kernel's own pages there, a
/// thread's kernel stack, are left alone. Takes time for the pages mapped,
/// not the length, so `munmap` of a huge range is quick. Same
/// precondition as `map_user_pages`; the caller's CR3 reload flushes the
/// TLB.
pub fn unmap_user_pages(l4_frame: PhysFrame, start: u64, count: u64, physical_memory_offset: VirtAddr) {
    let mut gone = Gone::new(l4_frame);
    let Some(end) = count.checked_mul(4096).and_then(|length| start.checked_add(length)) else { return };
    walk_range(l4_frame, start, end, physical_memory_offset, &mut |_, entry| {
        let flags = entry.flags();
        if programs_page(flags) {
            let frame = PhysFrame::containing_address(entry.addr());
            entry.set_unused();
            gone.add(frame);
        } else if past_end(flags) || zero_fill(flags) || file_page(flags) {
            forget_file_page(entry);
            entry.set_unused();
        }
        true
    });
    drop(gone);
    x86_64::instructions::interrupts::without_interrupts(|| {
        // (A core remembers tables that lead to nothing, too.)
        crate::kernel_lock::pause_others(l4_frame);
        prune_empty_tables(l4_frame, start, end, physical_memory_offset);
    });
}

/// Frames taken out of the page tables at `table`, which may be used for
/// something else only once no core remembers them there: they're given back
/// in batches, as asking the cores takes a while.
struct Gone {
    table: PhysFrame,
    frames: [PhysFrame; 128],
    count: usize,
}

impl Gone {
    fn new(table: PhysFrame) -> Gone {
        Gone { table, frames: [table; 128], count: 0 }
    }

    fn add(&mut self, frame: PhysFrame) {
        self.frames[self.count] = frame;
        self.count += 1;
        if self.count == self.frames.len() {
            self.give_back();
        }
    }

    fn give_back(&mut self) {
        if self.count == 0 {
            return;
        }
        x86_64::instructions::interrupts::without_interrupts(|| crate::kernel_lock::pause_others(self.table));
        for frame in &self.frames[..self.count] {
            unsafe { GlobalFrameAllocator.deallocate_frame(*frame) }; // or just this one's share
        }
        self.count = 0;
    }
}

impl Drop for Gone {
    fn drop(&mut self) {
        self.give_back();
    }
}

/// Whether the active page tables let a program do this at `addr`: read it,
/// write to it, or run it.
pub fn access_allowed(addr: u64, write: bool, execute: bool) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let mut required = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if write {
        required |= PageTableFlags::WRITABLE;
    }
    let offset = physical_memory_offset();
    let mut table = x86_64::registers::control::Cr3::read().0;
    for level in (1..=4u32).rev() {
        let entry = &unsafe { table_at(table, offset) }[((addr >> (12 + 9 * (level - 1))) & 0x1FF) as usize];
        let flags = entry.flags();
        if !flags.contains(required)
            || flags.contains(PageTableFlags::HUGE_PAGE)
            || execute && flags.contains(PageTableFlags::NO_EXECUTE)
        {
            return false;
        }
        let Ok(next) = entry.frame() else { return false };
        table = next;
    }
    true
}

/// madvise(MADV_DONTNEED): take the frames of the program's private,
/// anonymous pages among the `count` pages from page-aligned `start` in the
/// address space rooted at `l4_frame`, leaving `ZERO_FILL` markers with the
/// same protection, so they read as zeros from now on. Programs count on
/// the zeros: Go's allocator hands such memory out as new.
///
/// Shared pages stay, since what's in them is the mapping's, as on Linux.
/// So do pages that began as a file's (`PRIVATE_FILE`): on Linux one that
/// was written goes back to what the file holds; here it keeps what was
/// written, as nothing says which file it came from.
///
/// False if part of the range isn't mapped (apart from stack nobody has
/// touched yet); the rest is done all the same. Same precondition as
/// `map_user_pages`; the caller's CR3 reload flushes the TLB.
pub fn discard_user_pages(l4_frame: PhysFrame, start: u64, count: u64, physical_memory_offset: VirtAddr) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let Some(end) = count.checked_mul(4096).and_then(|length| start.checked_add(length)) else { return false };
    let stack = crate::elf::STACK_END - crate::elf::STACK_LIMIT..crate::elf::STACK_END;
    let (first, last) = (start.max(stack.start), end.min(stack.end));
    let mut gone = Gone::new(l4_frame);
    let mut expected = count - last.saturating_sub(first) / 4096;
    walk_range(l4_frame, start, end, physical_memory_offset, &mut |addr, entry| {
        let flags = entry.flags();
        if programs_entry(flags) && !stack.contains(&addr) {
            expected -= 1;
        }
        if !programs_page(flags) || flags.intersects(SHARED_MAPPING | PRIVATE_FILE) {
            return true;
        }
        let mut marker = ZERO_FILL | (flags & (PageTableFlags::NO_EXECUTE | INACCESSIBLE));
        if flags.intersects(PageTableFlags::WRITABLE | COPY_ON_WRITE) {
            marker |= PageTableFlags::WRITABLE;
        }
        let frame = PhysFrame::containing_address(entry.addr());
        entry.set_addr(PhysAddr::new(0), marker);
        gone.add(frame);
        true
    });
    expected == 0
}

/// Every entry in use (mapped, or a `PAST_END` marker) among the leaf
/// entries for `[start, end)` in the address space rooted at `l4_frame`,
/// in order, with its address, until `visit` returns false (then this
/// does too). A 2 MiB or 1 GiB page (only ever the kernel's) is visited
/// once, at the higher of its address and `start`. Tables that aren't
/// there are skipped whole, so this takes time for what's mapped, not for
/// the length. `end` must be in the user half.
fn walk_range(
    l4_frame: PhysFrame,
    start: u64,
    end: u64,
    offset: VirtAddr,
    visit: &mut dyn FnMut(u64, &mut PageTableEntry) -> bool,
) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let mut addr = start;
    while addr < end {
        // One table of pages at a time, found anew from the top: in between,
        // another of the program's threads may have changed the rest, and even
        // given tables back.
        let go_on = x86_64::instructions::interrupts::without_interrupts(|| {
            let mut table = unsafe { table_at(l4_frame, offset) };
            for level in (2..=4u32).rev() {
                let span = 1u64 << (12 + 9 * (level - 1));
                let entry = &mut table[(addr / span & 0x1FF) as usize];
                let next = (addr & !(span - 1)).saturating_add(span);
                if entry.flags().contains(PageTableFlags::HUGE_PAGE) {
                    let here = core::mem::replace(&mut addr, next);
                    return visit(here, entry);
                }
                let Ok(child) = entry.frame() else {
                    addr = next;
                    return true;
                };
                table = unsafe { table_at(child, offset) };
            }
            for entry in table.iter_mut().skip((addr >> 12 & 0x1FF) as usize) {
                if addr >= end {
                    break;
                }
                let here = addr;
                addr = addr.saturating_add(4096);
                if !entry.is_unused() && !visit(here, entry) {
                    return false;
                }
            }
            true
        });
        if !go_on {
            return false;
        }
    }
    true
}

/// Free the page tables covering `[start, end)` in the address space
/// rooted at `l4_frame` that have nothing left in them, deepest first, as
/// Linux's `free_pgtables` does after `munmap`; without this every 2 MiB
/// of address space a program ever used kept its table until exit. A
/// table is freed only where the kernel's own page tables have none
/// (`kernel_has_table`): under L4 entry 0 a process's tables are private
/// copies pointing into the kernel's, which aren't its to free. Same
/// precondition as `map_user_pages`.
fn prune_empty_tables(l4_frame: PhysFrame, start: u64, end: u64, offset: VirtAddr) {
    if start < end {
        unsafe { prune_level(l4_frame, 4, 0, start, end, offset) };
    }
}

unsafe fn prune_level(frame: PhysFrame, level: u8, base: u64, start: u64, end: u64, offset: VirtAddr) {
    use x86_64::structures::paging::PageTableFlags;
    let table = unsafe { table_at(frame, offset) };
    let shift = 12 + 9 * (level as u32 - 1);
    let (first, last) = (((start >> shift) & 0x1FF) as usize, (((end - 1) >> shift) & 0x1FF) as usize);
    for (i, entry) in table.iter_mut().enumerate().take(last + 1).skip(first) {
        let flags = entry.flags();
        if !flags.contains(PageTableFlags::PRESENT) || flags.contains(PageTableFlags::HUGE_PAGE) {
            continue;
        }
        let Ok(child) = entry.frame() else { continue };
        let addr = base | ((i as u64) << shift);
        if level > 2 {
            let span = 1u64 << shift;
            unsafe { prune_level(child, level - 1, addr, start.max(addr), end.min(addr + span), offset) };
        }
        let empty = unsafe { table_at(child, offset) }.iter().all(PageTableEntry::is_unused);
        if empty && !kernel_has_table(addr, level - 1, offset) {
            entry.set_unused();
            unsafe { GlobalFrameAllocator.deallocate_frame(child) };
        }
    }
}

/// Whether the kernel's own page tables have a table at `level` (3, 2 or
/// 1) covering `addr`, or a huge page above it.
fn kernel_has_table(addr: u64, level: u8, offset: VirtAddr) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let mut table = unsafe { table_at(kernel_l4_frame(), offset) };
    for parent in (level + 1..=4).rev() {
        let entry = &table[((addr >> (12 + 9 * (parent as u32 - 1))) & 0x1FF) as usize];
        let flags = entry.flags();
        if !flags.contains(PageTableFlags::PRESENT) {
            return false;
        }
        if parent == level + 1 || flags.contains(PageTableFlags::HUGE_PAGE) {
            return true;
        }
        let Ok(child) = entry.frame() else { return true };
        table = unsafe { table_at(child, offset) };
    }
    true
}

/// Move `start` past everything in use, up to `limit`, until `length` bytes
/// from it are free, in one pass over the page tables under `frame`
/// (`frame` is the table of level `level` for the addresses from `base`). True once they are. Every
/// `mmap` runs this over all the pages mapped below the answer, tens of
/// thousands in a big program, so it's kept simpler than `walk_range`.
unsafe fn skip_to_gap(
    frame: PhysFrame,
    level: u8,
    base: u64,
    start: &mut u64,
    limit: u64,
    length: u64,
    offset: VirtAddr,
) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let table = unsafe { table_at(frame, offset) };
    let span = 1u64 << (12 + 9 * (level as u32 - 1));
    let first = (start.saturating_sub(base) / span) as usize;
    let mut addr = base + first as u64 * span;
    for entry in table.iter().skip(first) {
        if addr >= limit {
            break;
        }
        if !entry.is_unused() {
            if addr > *start && addr - *start >= length {
                return true;
            }
            if level == 1 || entry.flags().contains(PageTableFlags::HUGE_PAGE) {
                *start = addr + span;
            } else if let Ok(child) = entry.frame()
                && unsafe { skip_to_gap(child, level - 1, addr, start, limit, length, offset) }
            {
                return true;
            }
        }
        addr += span;
    }
    false
}

/// The lowest page-aligned address in `[base, limit)` where `length`
/// bytes fit with nothing in use in the address space rooted at
/// `l4_frame` (no page of the program's, no `PAST_END` marker, nothing of
/// the kernel's, in its own tables either), and where `busy` doesn't object: given a candidate
/// range, it returns the end of a range claimed for a mapping still being
/// made that overlaps it, or None. How `mmap` picks an address, first
/// fit, so a freed range is handed out again, as Linux's
/// `get_unmapped_area` does (from the top down there; from the bottom
/// here). Takes time for the pages mapped below the answer.
pub fn find_free_range(
    l4_frame: PhysFrame,
    base: u64,
    limit: u64,
    length: u64,
    offset: VirtAddr,
    busy: &mut dyn FnMut(u64, u64) -> Option<u64>,
) -> Option<u64> {
    let mut start = base;
    loop {
        unsafe { skip_to_gap(l4_frame, 4, 0, &mut start, limit, length, offset) };
        let end = start.checked_add(length).filter(|&end| end <= limit)?;
        // The kernel's own regions (its heap above all, which a program's
        // table maps only where its threads' kernel stacks are), in the
        // 2 MiB granules `kernel_uses_region` refuses.
        let mut kernel = Some(window(offset)).filter(|window| start < window.end && window.start < end).map(|window| window.end);
        let (from, to) = (start & !0x1F_FFFF, (end + 0x1F_FFFF) & !0x1F_FFFF);
        walk_range(kernel_l4_frame(), from, to.min(crate::elf::USER_LIMIT), offset, &mut |addr, _| {
            kernel = kernel.max(Some((addr & !0x1F_FFFF) + 0x20_0000));
            false
        });
        if let Some(next) = kernel {
            start = next;
        } else if let Some(claimed_end) = busy(start, end) {
            start = (claimed_end + 4095) & !4095;
        } else {
            return Some(start);
        }
    }
}

/// Whether every one of the `count` pages from `start` in the address
/// space rooted at `l4_frame` is part of one of the program's mappings
/// (`programs_entry`): what `msync` requires, or it's OutOfMemory.
pub fn all_programs_pages(l4_frame: PhysFrame, start: u64, count: u64, offset: VirtAddr) -> bool {
    let Some(end) = count.checked_mul(4096).and_then(|length| start.checked_add(length)) else { return false };
    let mut found = 0u64;
    walk_range(l4_frame, start, end, offset, &mut |_, entry| {
        found += programs_entry(entry.flags()) as u64;
        true
    });
    found == count
}

/// The leaf entry for page-aligned `addr` in the address space rooted at
/// `l4_frame`, if the tables down to it are there (it may be unused).
fn leaf_entry(l4_frame: PhysFrame, addr: u64, offset: VirtAddr) -> Option<&'static mut PageTableEntry> {
    use x86_64::structures::paging::PageTableFlags;
    let mut table = unsafe { table_at(l4_frame, offset) };
    for level in (2..=4u32).rev() {
        let entry = &table[((addr >> (12 + 9 * (level - 1))) & 0x1FF) as usize];
        let flags = entry.flags();
        if !flags.contains(PageTableFlags::PRESENT) || flags.contains(PageTableFlags::HUGE_PAGE) {
            return None;
        }
        table = unsafe { table_at(entry.frame().ok()?, offset) };
    }
    Some(&mut table[((addr >> 12) & 0x1FF) as usize])
}

/// Put a `PAST_END` marker at page-aligned `addr` in the address space
/// rooted at `l4_frame`, which must have nothing there. False if it
/// can't (something's there, the kernel uses the region, or there's no
/// memory for a page table). Same precondition as `map_user_pages`.
pub fn map_past_end(l4_frame: PhysFrame, addr: u64, offset: VirtAddr) -> bool {
    map_marker(l4_frame, addr, offset, PAST_END)
}

/// Put a `ZERO_FILL` marker at page-aligned `addr` in the address space
/// rooted at `l4_frame`, which must have nothing there: a page that reads
/// as zeros, writable and executable as asked, given a frame once
/// touched. False as for `map_past_end`.
pub fn map_zero_fill(l4_frame: PhysFrame, addr: u64, offset: VirtAddr, writable: bool, executable: bool) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let mut flags = ZERO_FILL;
    if writable {
        flags |= PageTableFlags::WRITABLE;
    }
    if !executable {
        flags |= no_execute();
    }
    map_marker(l4_frame, addr, offset, flags)
}

/// Put an entry that isn't present, holding `marker`'s bits, at
/// page-aligned `addr` in the address space rooted at `l4_frame`, which
/// must have nothing there.
fn map_marker(l4_frame: PhysFrame, addr: u64, offset: VirtAddr, marker: x86_64::structures::paging::PageTableFlags) -> bool {
    map_marker_with(l4_frame, addr, offset, PhysAddr::new(0), marker)
}

/// The same, with something in place of the frame's address.
fn map_marker_with(
    l4_frame: PhysFrame,
    addr: u64,
    offset: VirtAddr,
    instead: PhysAddr,
    marker: x86_64::structures::paging::PageTableFlags,
) -> bool {
    use x86_64::structures::paging::{Page, PageTableFlags};
    let Ok(page) = VirtAddr::try_new(addr).map(Page::<Size4KiB>::containing_address) else { return false };
    if kernel_uses_region(addr, offset) {
        return false;
    }
    // `map_to` builds the tables down to the entry (and refuses one in use).
    // Never as present, not even for a moment: another core may be running
    // the program.
    let mut mapper = unsafe { OffsetPageTable::new(table_at(l4_frame, offset), offset) };
    let instead = PhysFrame::containing_address(instead);
    map_whole(&mut mapper, page, instead, marker - PageTableFlags::PRESENT).is_ok_and(|flush| {
        flush.ignore();
        true
    })
}

/// Put a `FILE_PAGE` marker for page `index` of `file` at page-aligned `addr`
/// in the address space rooted at `l4_frame`, which must have nothing there.
/// `flags` are what the page has when it's touched, without PRESENT and
/// USER_ACCESSIBLE. False as for `map_past_end`, and if the file is too long.
pub fn map_file_page(
    l4_frame: PhysFrame,
    addr: u64,
    offset: VirtAddr,
    file: &crate::mapped::Held,
    index: u64,
    flags: x86_64::structures::paging::PageTableFlags,
) -> bool {
    file.entry(index).is_some_and(|entry| map_counted(l4_frame, addr, offset, entry, FILE_PAGE | flags))
}

/// Say that the address space rooted at `l4_frame` runs `file`: with a marker
/// above all that a program can use (src/mapped.rs).
pub fn map_program(l4_frame: PhysFrame, offset: VirtAddr, file: &crate::mapped::Held) -> bool {
    map_counted(l4_frame, crate::elf::USER_LIMIT, offset, file.program(), FILE_PAGE | INACCESSIBLE)
}

/// Take that marker away: nothing runs there any more.
pub fn unmap_program(l4_frame: PhysFrame, offset: VirtAddr) {
    if let Some(entry) = leaf_entry(l4_frame, crate::elf::USER_LIMIT, offset) {
        forget_file_page(entry);
        entry.set_unused();
    }
}

/// Put a `FILE_PAGE` marker there that has been counted (src/mapped.rs).
fn map_counted(
    l4_frame: PhysFrame,
    addr: u64,
    offset: VirtAddr,
    entry: PhysAddr,
    flags: x86_64::structures::paging::PageTableFlags,
) -> bool {
    let done = map_marker_with(l4_frame, addr, offset, entry, flags);
    if !done {
        crate::mapped::let_go(entry);
    }
    done
}

/// Whether new pages can go on after the program's page at page-aligned
/// `addr` without a file to take them from: it's private memory that began as
/// zeros. Same precondition as `map_user_pages`.
pub fn grows_with_zeros(l4_frame: PhysFrame, addr: u64, offset: VirtAddr) -> bool {
    leaf_entry(l4_frame, addr, offset).is_some_and(|entry| {
        let flags = entry.flags();
        programs_entry(flags) && !past_end(flags) && !flags.intersects(SHARED_MAPPING | PRIVATE_FILE)
    })
}

/// mremap(): move the `count` pages from page-aligned `from` to `to`, both in
/// the address space rooted at `l4_frame`, with all there is to know about
/// each: its frame, its protection, who shares it. All of them must be the
/// program's (`all_programs_pages`), and there must be nothing at `to`.
/// False, with nothing moved, if there's no memory for page tables. Same
/// precondition as `map_user_pages`.
pub fn move_user_pages(l4_frame: PhysFrame, from: u64, to: u64, count: u64, offset: VirtAddr) -> bool {
    // Every table first, by way of pages that nobody may touch.
    for i in 0..count {
        if !map_marker(l4_frame, to + i * 4096, offset, ZERO_FILL | INACCESSIBLE) {
            unmap_user_pages(l4_frame, to, i, offset);
            return false;
        }
    }
    for i in 0..count {
        x86_64::instructions::interrupts::without_interrupts(|| {
            let (old, new) = (leaf_entry(l4_frame, from + i * 4096, offset), leaf_entry(l4_frame, to + i * 4096, offset));
            // (Another thread may have unmapped either of them meanwhile.)
            if let (Some(old), Some(new)) = (old, new)
                && zero_fill(new.flags())
            {
                *new = old.clone();
                old.set_unused();
            }
        });
    }
    // Nothing's left there to unmap, but the tables, and what other cores
    // remember of them.
    unmap_user_pages(l4_frame, from, count, offset);
    true
}

/// Give the `ZERO_FILL` page at `addr` in the active address space its
/// frame: zeroed, with the protection the marker kept. False if there's
/// no such marker there, it's PROT_NONE, or there's no memory. Called with
/// the program's page table active, as `populate_stack_page` is: from the
/// page-fault handler, and before the kernel reads or writes the page.
pub fn populate_zero_fill(addr: VirtAddr) -> bool {
    use x86_64::registers::control::Cr3;
    use x86_64::structures::paging::PageTableFlags;

    x86_64::instructions::interrupts::without_interrupts(|| {
        let offset = physical_memory_offset();
        let (active, cr3_flags) = Cr3::read();
        if active == kernel_l4_frame() {
            return false;
        }
        let page = addr.as_u64() & !0xfff;
        let Some(entry) = leaf_entry(active, page, offset) else { return false };
        let marker = entry.flags();
        if !zero_fill(marker) || marker.contains(INACCESSIBLE) {
            return false;
        }
        let mut allocator = KernelCr3Allocator { active, flags: cr3_flags };
        let Some(frame) = allocator.allocate_frame() else { return false };
        unsafe { core::ptr::write_bytes((offset + frame.start_address().as_u64()).as_mut_ptr::<u8>(), 0, 4096) };
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::USER_ACCESSIBLE
            | (marker & (PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE));
        entry.set_addr(frame.start_address(), flags);
        x86_64::instructions::tlb::flush(VirtAddr::new(page));
        true
    })
}

/// What came of giving a page its contents.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Filled {
    Yes,
    /// There's nothing there that could be.
    No,
    /// It's a file's, and can't be read just now, with interrupts off.
    Later,
    /// They can't be had: the disk failed, the file has become shorter, or
    /// there's no memory.
    Failed,
}

/// How many pages one fault maps at most, those around it that are in memory
/// already: programs seldom stay within a page.
const AROUND: usize = 16;

/// Give the `FILE_PAGE` at `addr` in the active address space its page, from
/// the page cache or the disk, and the ones around it theirs if they're in the
/// cache. Called with the program's page table active, as `populate_zero_fill`
/// is, but with interrupts on, as it may have to wait for the disk: with them
/// off it's `Later`.
///
/// While it waits, another of the program's threads may touch the same page, or
/// unmap it, or map something else there. So the entry is looked at again
/// before it's changed, and if it isn't what it was, that's `Yes` too: whoever
/// asked tries again, and finds what's there now.
pub fn populate_file_page(addr: VirtAddr) -> Filled {
    use x86_64::registers::control::Cr3;
    use x86_64::instructions::interrupts;

    let active = Cr3::read().0;
    if active == kernel_l4_frame() || !file_page_at(addr) {
        return Filled::No;
    }
    if !interrupts::are_enabled() {
        return Filled::Later;
    }
    let offset = physical_memory_offset();
    let page = addr.as_u64() & !0xfff;
    crate::scheduler::with_kernel_page_table(|| {
        // The file, and what the entries around the page are, all of one table.
        let first = page & !(AROUND as u64 * 4096 - 1);
        let own = ((page - first) / 4096) as usize;
        let mut entries: [Option<PageTableEntry>; AROUND] = [const { None }; AROUND];
        let found = interrupts::without_interrupts(|| {
            let usable = |entry: &PageTableEntry| file_page(entry.flags()) && !entry.flags().contains(INACCESSIBLE);
            for (i, copy) in entries.iter_mut().enumerate() {
                *copy = leaf_entry(active, first + i as u64 * 4096, offset).filter(|entry| usable(entry)).map(|entry| entry.clone());
            }
            crate::mapped::file(entries[own].as_ref()?.addr())
        });
        // (Gone since, or something else by now: whoever asked looks again.)
        let Some((file, index)) = found else { return Filled::Yes };
        let Some(entry) = entries[own].take() else { return Filled::Yes };
        let frame = match file.map_page(index, false) {
            Ok(frame) => frame,
            // As many have it already as can be counted: a copy, then.
            Err(Error::OutOfMemory) if entry.flags().contains(PRIVATE_FILE) => match copy_of_page(&file, index) {
                Some(frame) => frame,
                None => return Filled::Failed,
            },
            Err(_) => return Filled::Failed,
        };
        put_file_page(active, page, &entry, frame, offset);

        // Those of the same file, as many pages before or after as addresses.
        let same = |i: usize, other: &PageTableEntry| {
            let apart = (i as u64).wrapping_sub(own as u64).wrapping_mul(4096);
            other.addr().as_u64() == entry.addr().as_u64().wrapping_add(apart)
        };
        let wanted = core::array::from_fn(|i| {
            entries[i].as_ref().filter(|other| same(i, other)).map(|_| index.wrapping_add(i as u64).wrapping_sub(own as u64))
        });
        for (i, frame) in file.map_cached::<AROUND>(&wanted).into_iter().enumerate() {
            if let (Some(frame), Some(entry)) = (frame, &entries[i]) {
                put_file_page(active, first + i as u64 * 4096, entry, frame, offset);
            }
        }
        Filled::Yes
    })
}

/// Whether there's a `FILE_PAGE` marker at `addr` in the active address space,
/// of a page that may be touched.
pub fn file_page_at(addr: VirtAddr) -> bool {
    let table = x86_64::registers::control::Cr3::read().0;
    x86_64::instructions::interrupts::without_interrupts(|| {
        leaf_entry(table, addr.as_u64() & !0xfff, physical_memory_offset())
            .is_some_and(|entry| file_page(entry.flags()) && !entry.flags().contains(INACCESSIBLE))
    })
}

/// A frame of its own with page `index` of `file`.
fn copy_of_page(file: &crate::cache::Inode, index: u64) -> Option<PhysFrame> {
    let frame = GlobalFrameAllocator.allocate_frame()?;
    let at = physical_memory_offset() + frame.start_address().as_u64();
    let bytes = unsafe { &mut *at.as_mut_ptr::<[u8; 4096]>() };
    bytes.fill(0);
    if !matches!(file.read(index * 4096, bytes), Ok(count) if count != 0) {
        unsafe { GlobalFrameAllocator.deallocate_frame(frame) };
        return None;
    }
    Some(frame)
}

/// Turn the `FILE_PAGE` marker at `page` into a page with `frame`, if it's
/// still `was`; if not, `frame` (or this share of it) is given back.
fn put_file_page(table: PhysFrame, page: u64, was: &PageTableEntry, frame: PhysFrame, offset: VirtAddr) {
    use x86_64::structures::paging::PageTableFlags;
    let put = x86_64::instructions::interrupts::without_interrupts(|| {
        let same = |entry: &&mut PageTableEntry| entry.addr() == was.addr() && entry.flags() == was.flags();
        let Some(entry) = leaf_entry(table, page, offset).filter(same) else { return false };
        let flags = (was.flags() - FILE_PAGE) | PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        entry.set_addr(frame.start_address(), flags);
        crate::mapped::let_go(was.addr());
        true
    });
    if !put {
        unsafe { GlobalFrameAllocator.deallocate_frame(frame) };
    }
}

/// Whether `addr` falls on a `PAST_END` marker in the active address
/// space: the fault there is SIGBUS, not SIGSEGV.
pub fn past_end_at(addr: u64) -> bool {
    use x86_64::registers::control::Cr3;
    VirtAddr::try_new(addr).is_ok()
        && leaf_entry(Cr3::read().0, addr & !0xfff, physical_memory_offset()).is_some_and(|entry| past_end(entry.flags()))
}

/// Allocates frames for page tables while a program's page table is
/// active, by switching to the kernel's around each allocation (the frame
/// allocator's state is on the kernel heap, which the program's table
/// doesn't map). The kernel stack this runs on is mapped in both.
struct KernelCr3Allocator {
    active: PhysFrame,
    flags: x86_64::registers::control::Cr3Flags,
}

unsafe impl FrameAllocator<Size4KiB> for KernelCr3Allocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        use x86_64::registers::control::Cr3;
        unsafe { Cr3::write(kernel_l4_frame(), self.flags) };
        let frame = GlobalFrameAllocator.allocate_frame();
        unsafe { Cr3::write(self.active, self.flags) };
        frame
    }
}

/// Grow the program's stack down to `addr`, if it's in the stack's
/// reserved region (`elf::STACK_END - elf::STACK_LIMIT` up to
/// `elf::STACK_END`) and nothing is mapped there: map a zeroed page, with
/// the protection of the nearest stack page above it (as a page of
/// Linux's stack VMA would have). Pages between stay unmapped until
/// touched. False otherwise: past the limit, already mapped, no stack
/// above it any more (the program unmapped it), or out of memory.
///
/// Called with the program's page table active: from the page-fault
/// handler, and from `user_range_mapped` before the kernel reads or
/// writes a program's memory, so a syscall can be given a buffer on a
/// part of the stack nobody touched yet, as on Linux.
pub fn populate_stack_page(addr: VirtAddr) -> bool {
    use crate::elf::{STACK_END, STACK_LIMIT};
    use x86_64::registers::control::Cr3;
    use x86_64::structures::paging::{Mapper, Page, PageTableFlags};

    let addr = addr.as_u64();
    if !(STACK_END - STACK_LIMIT..STACK_END).contains(&addr) {
        return false;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let offset = physical_memory_offset();
        let (active, cr3_flags) = Cr3::read();
        if active == kernel_l4_frame() {
            return false; // not a program's address space
        }
        let page = addr & !0xfff;
        if leaf_entry(active, page, offset).is_some_and(|entry| !entry.is_unused()) {
            return false;
        }
        let mut above = page + 4096;
        let flags = loop {
            if above >= STACK_END {
                return false;
            }
            match leaf_entry(active, above, offset) {
                Some(entry) if !entry.is_unused() => break entry.flags(),
                _ => above += 4096,
            }
        };
        // One given back with madvise is a marker, with its protection.
        let given_back = zero_fill(flags) && !flags.contains(INACCESSIBLE);
        if !given_back && !flags.contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE) {
            return false; // PROT_NONE, a file's end, or the kernel's
        }
        let mut new = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | (flags & PageTableFlags::NO_EXECUTE);
        if flags.intersects(PageTableFlags::WRITABLE | COPY_ON_WRITE) {
            new |= PageTableFlags::WRITABLE;
        }
        let mut allocator = KernelCr3Allocator { active, flags: cr3_flags };
        let Some(frame) = allocator.allocate_frame() else { return false };
        unsafe { core::ptr::write_bytes((offset + frame.start_address().as_u64()).as_mut_ptr::<u8>(), 0, 4096) };
        let mut mapper = unsafe { OffsetPageTable::new(table_at(active, offset), offset) };
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(page));
        match unsafe { mapper.map_to_with_table_flags(page, frame, new, user_table_flags(), &mut allocator) } {
            Ok(flush) => {
                flush.flush();
                true
            }
            Err(_) => {
                unsafe { Cr3::write(kernel_l4_frame(), cr3_flags) };
                unsafe { GlobalFrameAllocator.deallocate_frame(frame) };
                unsafe { Cr3::write(active, cr3_flags) };
                false
            }
        }
    })
}

/// The counterpart to `new_address_space`: free every physical frame owned
/// exclusively by the isolated address space rooted at `l4_frame` — every
/// `PT_LOAD` segment `elf::load` mapped, the user stack it added, every
/// intermediate L3/L2/L1 table `map_to` allocated along the way to reach
/// any of those, and the L4 table itself — back to `frame_allocator` for
/// reuse. Called from `scheduler::reap_zombie` once an isolated thread has
/// exited for good.
///
/// The L4 entries covering `physical_memory_offset` and the kernel's image,
/// cloned in from the kernel's own table, are deliberately skipped rather
/// than walked into;
/// so is everything under entry 0 that still matches the kernel's own
/// tables (`free_private_copy` — only the private L3/L2 copies and
/// whatever the process itself mapped beneath them are freed). Those
/// are they're shared with
/// the kernel's own address space (and every other isolated one), not
/// owned by this one, so freeing anything reachable through them would
/// pull frames out from under whichever address space is actually still
/// using them — that's the whole distinction `new_address_space`'s own doc
/// comment draws between "shared" and "everything else".
///
/// `borrowed_data_range` covers the one other kind of not-actually-owned
/// mapping an isolated address space can hold: `scheduler::spawn_isolated`
/// deliberately maps this thread's own *kernel*-mode stack — ordinary
/// kernel-heap memory, backed by frames the heap allocator (not
/// `frame_allocator`) is responsible for — into this table too, at whatever
/// virtual address `alloc::alloc::alloc` happened to place it. Its own
/// intermediate L3/L2/L1 tables really are private to this address space
/// (nothing else points at them) and get freed normally, but the *leaf*
/// frame each of those pages ultimately resolves to is the exact same
/// physical memory `reap_zombie` hands back to the heap allocator via a
/// separate `alloc::alloc::dealloc` call — so it must not *also* come back
/// through `frame_allocator` here, or the same physical frame ends up on
/// both allocators' free lists at once, double-issued to whichever one gets
/// asked for a frame next.
///
/// # Safety
/// `l4_frame` must be the L4 frame of an isolated address space built by
/// `new_address_space` (so its shared entries really are just clones, not
/// pointers to memory this address space owns), and must not be — and must
/// never again be — the active table in CR3 on this or any other CPU: every
/// frame this walks is hand back to `frame_allocator` for immediate reuse,
/// so any lingering reference to one (a stale TLB entry included) becomes a
/// use-after-free the instant something else is mapped over it.
/// `physical_memory_offset` must satisfy the same precondition as
/// `new_address_space`.
pub unsafe fn free_address_space(
    l4_frame: PhysFrame,
    physical_memory_offset: VirtAddr,
    borrowed_data_range: core::ops::Range<u64>,
    frame_allocator: &mut impl FrameDeallocator<Size4KiB>,
) {
    use x86_64::structures::paging::PageTableFlags;

    let l4_table = unsafe { table_at(l4_frame, physical_memory_offset) };
    let offset_p4_index = usize::from(physical_memory_offset.p4_index());

    let kernel_l4_table = unsafe { table_at(kernel_l4_frame(), physical_memory_offset) };
    if let (Ok(own), Ok(kernels)) = (l4_table[0].frame(), kernel_l4_table[0].frame()) {
        if own != kernels {
            unsafe {
                free_private_copy(own, kernels, 3, 0, physical_memory_offset, &borrowed_data_range, frame_allocator)
            };
        }
    }

    for (i, entry) in l4_table.iter().enumerate() {
        if i == 0 || i == offset_p4_index || i == kernel_image_index() {
            continue; // handled above / shared with the kernel's own address space
        }
        if !entry.flags().contains(PageTableFlags::PRESENT) {
            continue;
        }
        let l3_frame = entry.frame().expect("present L4 entry with no frame (huge page?)");
        let base_addr = (i as u64) << 39;
        unsafe {
            free_table(
                l3_frame,
                3,
                base_addr,
                physical_memory_offset,
                &borrowed_data_range,
                frame_allocator,
            )
        };
    }

    unsafe { frame_allocator.deallocate_frame(l4_frame) };
}

/// Free a private copy (`privatize_table`) of the kernel table `kernel_frame`,
/// at `level`: every entry that still matches the kernel's is shared and
/// skipped; an entry that's itself a further private copy of a kernel table
/// is recursed into the same way; anything else is this process's own and
/// is freed outright (`free_table`). Then the copy itself.
///
/// Relies on the kernel never removing or replacing a low-memory mapping
/// after boot: an entry that differs from the kernel's is taken to be this
/// process's own.
unsafe fn free_private_copy(
    frame: PhysFrame,
    kernel_frame: PhysFrame,
    level: u8,
    base_addr: u64,
    physical_memory_offset: VirtAddr,
    borrowed_data_range: &core::ops::Range<u64>,
    frame_allocator: &mut impl FrameDeallocator<Size4KiB>,
) {
    use x86_64::structures::paging::PageTableFlags;

    let table = unsafe { table_at(frame, physical_memory_offset) };
    let kernel_table = unsafe { table_at(kernel_frame, physical_memory_offset) };
    let shift = 12 + 9 * (level as u32 - 1);
    for (i, (entry, kernel_entry)) in table.iter().zip(kernel_table.iter()).enumerate() {
        if !entry.flags().contains(PageTableFlags::PRESENT) {
            if level == 1 {
                forget_file_page(entry);
            }
            continue;
        }
        let kernel_present = kernel_entry.flags().contains(PageTableFlags::PRESENT);
        if kernel_present && entry.addr() == kernel_entry.addr() {
            continue; // still the kernel's own: shared
        }
        let child = entry.frame().expect("present page-table entry with no frame (huge page?)");
        let child_addr = base_addr | ((i as u64) << shift);
        let kernel_child = if kernel_present { kernel_entry.frame().ok() } else { None };
        match kernel_child {
            Some(kernel_child) if level > 1 => unsafe {
                free_private_copy(
                    child,
                    kernel_child,
                    level - 1,
                    child_addr,
                    physical_memory_offset,
                    borrowed_data_range,
                    frame_allocator,
                )
            },
            _ if level > 1 => unsafe {
                free_table(child, level - 1, child_addr, physical_memory_offset, borrowed_data_range, frame_allocator)
            },
            _ if !borrowed_data_range.contains(&child_addr) => unsafe {
                frame_allocator.deallocate_frame(child)
            },
            _ => {}
        }
    }
    unsafe { frame_allocator.deallocate_frame(frame) };
}

/// Reinterpret `frame` as a page table, through the physical-memory-offset
/// alias — the same access pattern `active_level_4_table` and
/// `new_address_space` already use, safe for the same reason: the whole of
/// physical memory is mapped there in every address space this kernel ever
/// builds, so this works no matter which table happens to be active in CR3
/// right now.
unsafe fn table_at(frame: PhysFrame, physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    let virt = physical_memory_offset + frame.start_address().as_u64();
    unsafe { &mut *virt.as_mut_ptr::<PageTable>() }
}

/// Free an owned page-table subtree: every present entry in the table at
/// `frame` (an L3, L2, or L1 table, per `level` — 3, 2, or 1), and `frame`
/// itself. `level` distinguishes "this entry points at another table"
/// (levels 3 and 2, where every present entry gets walked into recursively)
/// from "this entry points at an actual data frame" (level 1, an L1/leaf
/// table, where every present entry is one of the pages `elf::map_segment`
/// or `scheduler::spawn_isolated` mapped) — the only structural difference
/// between the four page-table levels, once L4's own shared-vs-owned split
/// has already been handled by `free_address_space`'s caller.
///
/// `base_addr` is the virtual address prefix fixed by every index walked to
/// reach `frame` so far (the L4 index this descended from, shifted into
/// bits 39-47, then this table's own index at each recursive step) — kept
/// alongside the physical walk purely so a leaf entry's *virtual* address
/// can be checked against `borrowed_data_range` before deciding whether its
/// data frame is actually this address space's to free (see
/// `free_address_space`'s doc comment on `borrowed_data_range`). Plain
/// `u64` rather than `VirtAddr`: every value this builds is a 4 KiB-aligned
/// page address assembled purely from 9-bit table indices, so it's already
/// exactly what `VirtAddr::new` would return, without that constructor's
/// canonical-address check ever coming into it.
unsafe fn free_table(
    frame: PhysFrame,
    level: u8,
    base_addr: u64,
    physical_memory_offset: VirtAddr,
    borrowed_data_range: &core::ops::Range<u64>,
    frame_allocator: &mut impl FrameDeallocator<Size4KiB>,
) {
    use x86_64::structures::paging::PageTableFlags;

    let table = unsafe { table_at(frame, physical_memory_offset) };
    let shift = 12 + 9 * (level as u32 - 1);
    for (i, entry) in table.iter().enumerate() {
        if !entry.flags().contains(PageTableFlags::PRESENT) {
            if level == 1 {
                forget_file_page(entry);
            }
            continue;
        }
        let child = entry.frame().expect("present page-table entry with no frame (huge page?)");
        let child_addr = base_addr | ((i as u64) << shift);
        if level > 1 {
            unsafe {
                free_table(
                    child,
                    level - 1,
                    child_addr,
                    physical_memory_offset,
                    borrowed_data_range,
                    frame_allocator,
                )
            };
        } else if !borrowed_data_range.contains(&child_addr) {
            unsafe { frame_allocator.deallocate_frame(child) };
        }
    }
    unsafe { frame_allocator.deallocate_frame(frame) };
}

/// A mapper over the address space whose L4 table is `l4_frame`, whether
/// or not it's the active one.
///
/// # Safety
/// `l4_frame` must be a live L4 table, and nothing else may be changing it
/// while the mapper is used.
pub unsafe fn mapper_for(l4_frame: PhysFrame, physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    unsafe { OffsetPageTable::new(table_at(l4_frame, physical_memory_offset), physical_memory_offset) }
}

/// Depth-first over an address space's tables, calling `visit` with the
/// address and page-table entry of every 4 KiB page of the program's
/// (`programs_entry`: `PAST_END` markers included), until
/// it returns false. Skips L4 entry `skip_index` (the physical-memory map).
/// Only descends into tables marked USER_ACCESSIBLE (and every L4 entry):
/// user pages only ever live in tables built for them, never in the
/// kernel's shared ones (see `new_address_space`).
fn walk_user_pages(
    frame: PhysFrame,
    level: u8,
    base: u64,
    offset: VirtAddr,
    skip_index: usize,
    visit: &mut dyn FnMut(u64, &mut PageTableEntry) -> bool,
) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let table = unsafe { table_at(frame, offset) };
    let shift = 12 + 9 * (level as u32 - 1);
    for (i, entry) in table.iter_mut().enumerate() {
        let flags = entry.flags();
        let mut addr = base | ((i as u64) << shift);
        if level == 1 {
            if programs_entry(flags) && !visit(addr, entry) {
                return false;
            }
            continue;
        }
        if !flags.contains(PageTableFlags::PRESENT) || (level == 4 && i == skip_index) {
            continue;
        }
        if level == 4 && i >= 256 {
            addr |= 0xFFFF_0000_0000_0000; // sign-extend the upper half
        }
        if flags.contains(PageTableFlags::HUGE_PAGE) {
            continue; // only the kernel's mappings use huge pages
        }
        if flags.contains(PageTableFlags::USER_ACCESSIBLE) || level == 4 {
            let Ok(child) = entry.frame() else { continue };
            if !walk_user_pages(child, level - 1, addr, offset, skip_index, visit) {
                return false;
            }
        }
    }
    true
}

/// How many user pages address space `l4_frame` has mapped (its
/// resident size: everything is resident, nothing is swapped). A page
/// shared copy-on-write with another process counts in both, as Linux's
/// RSS does. Interrupts have to be off since `l4_frame` was known to be in
/// use, or its process may end and its tables be freed meanwhile.
pub fn count_user_pages(l4_frame: PhysFrame) -> u64 {
    let offset = physical_memory_offset();
    let mut count = 0;
    walk_user_pages(l4_frame, 4, 0, offset, usize::from(offset.p4_index()), &mut |_, entry| {
        count += programs_page(entry.flags()) as u64;
        true
    });
    count
}

// ------------------------------------------------------------------
// Copy-on-write: fork shares pages instead of copying them.
// ------------------------------------------------------------------

/// Marks a page table entry as copy-on-write: the page is shared with
/// another address space (or was, until it exited), mapped read-only, and
/// gets a private writable copy the first time it's written to. One of
/// the bits the CPU leaves to the operating system.
pub const COPY_ON_WRITE: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_9;

/// Another spare bit: the page is the program's but it may not touch it
/// (PROT_NONE: a guard page under a thread's stack, or space reserved for
/// later). Such a page stays present, so its frame is still tracked and
/// freed with the rest, but without USER_ACCESSIBLE, so any access from
/// ring 3 faults and the kernel's user-pointer checks refuse it. This bit
/// is what tells it apart from the kernel's own pages in the address
/// space (a thread's kernel stack), which mustn't be touched at all.
pub const INACCESSIBLE: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_11;

/// And one more: a shared mapping that may be made writable (anonymous
/// shared memory, or a file opened for writing), so `mprotect` can give
/// write access back. Its page-cache pages are tracked for write-back from
/// the start, writable or not.
pub const MAY_WRITE: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_52;

/// Whether a leaf entry with `flags` maps a page of the program's own:
/// usable (USER_ACCESSIBLE) or PROT_NONE (`INACCESSIBLE`).
fn programs_page(flags: x86_64::structures::paging::PageTableFlags) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    flags.contains(PageTableFlags::PRESENT)
        && flags.intersects(PageTableFlags::USER_ACCESSIBLE | INACCESSIBLE)
        && !flags.contains(PageTableFlags::HUGE_PAGE)
}

/// Another spare bit: the page belongs to a shared mapping (`MAP_SHARED`,
/// of a file or anonymous memory), so `fork` gives the child the same
/// frame with the same permissions instead of making it copy-on-write:
/// writes by either process are seen by both, and by the file.
pub const SHARED_MAPPING: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_10;

/// A bit in an entry that *isn't* present (the CPU ignores every bit of
/// those): a page of a file mapping past the end of the file. It has no
/// frame, but it's part of the mapping, as Linux's VMA covers the whole
/// length asked for: touching it is SIGBUS, `mprotect` and `munmap` over
/// the mapping take it in, and nothing else is mapped there until it's
/// unmapped. The x86_64 crate's mapper sees any nonzero entry as used, so
/// mapping over one fails like mapping over a real page.
pub const PAST_END: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_53;

/// Whether a leaf entry with `flags` is a `PAST_END` marker.
fn past_end(flags: x86_64::structures::paging::PageTableFlags) -> bool {
    !flags.contains(x86_64::structures::paging::PageTableFlags::PRESENT) && flags.contains(PAST_END)
}

/// Whether a leaf entry with `flags` is part of a mapping of the
/// program's: a page of its own (`programs_page`) or a `PAST_END` marker.
fn programs_entry(flags: x86_64::structures::paging::PageTableFlags) -> bool {
    programs_page(flags) || past_end(flags) || zero_fill(flags) || file_page(flags)
}

/// The page is the screen's, and writes to it are gathered and sent many at
/// a time (see `set_write_combining`, which gives this bit that meaning).
pub const GATHERED: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::WRITE_THROUGH;

/// Another bit in an entry that isn't present: a page of the program's
/// that reads as zeros and gets a frame only when first touched (a
/// program's BSS past its file data, as Linux maps it anonymous and
/// unpopulated). The entry keeps the page's protection in WRITABLE,
/// NO_EXECUTE and `INACCESSIBLE`, as a present one would; the CPU ignores
/// all of it. `populate_zero_fill` turns it into a real page, on a fault
/// or before the kernel touches it. Like a `PAST_END` marker, it's part of
/// the program's memory for `munmap`, `mprotect`, `fork` and `mmap`.
pub const ZERO_FILL: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_54;

/// The page began as a file's (a private file mapping, or a program's code
/// and data), so what it held before the program wrote to it isn't zeros:
/// `discard_user_pages` leaves it alone.
pub const PRIVATE_FILE: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_55;

/// Whether a leaf entry with `flags` is a `ZERO_FILL` marker.
fn zero_fill(flags: x86_64::structures::paging::PageTableFlags) -> bool {
    !flags.contains(x86_64::structures::paging::PageTableFlags::PRESENT) && flags.contains(ZERO_FILL)
}

/// How many physical frames `SHARES` covers: 4 GiB worth. A frame above
/// that can't be shared, so `fork` copies it instead.
const TRACKED_FRAMES: usize = 1 << 20;

/// For each physical frame, how many address spaces map it *besides* the
/// first: 0 (the default for every frame, so allocating needs no
/// bookkeeping) means one owner. `fork` adds one per page it shares,
/// freeing a frame takes one off and only really frees it at 0, and a
/// copy-on-write fault on a frame at 0 just makes it writable again,
/// since nobody else has it any more.
///
/// Not on the heap: the page-fault handler reads it while a process's
/// page table, which doesn't map the heap, is active. It's 256 frames of
/// memory reached through the map of all physical memory, which every
/// address space has.
/// One byte per frame is enough: at most `MAX_THREADS` (256) address
/// spaces exist, and a page they all had would just be copied for the
/// last. Until it's set up (`init_shares`) nothing is shared.
static SHARES: AtomicU64 = AtomicU64::new(0);

/// Set up `SHARES`, all zero. Once, at boot, after the frame allocator,
/// the physical-memory offset and the heap (taking contiguous frames can
/// put skipped ones on the free list, which is on the heap), and before
/// any `fork`.
pub fn init_shares() {
    let physical_memory_offset = physical_memory_offset();
    let pages = (TRACKED_FRAMES / 4096) as u64;
    if let Some(frame) = allocate_contiguous(pages) {
        let base = physical_memory_offset.as_u64() + frame.start_address().as_u64();
        unsafe { core::ptr::write_bytes(base as *mut u8, 0, TRACKED_FRAMES) };
        SHARES.store(base, Ordering::SeqCst);
    }
}

/// Where the screen's pixels are, in physical memory: from, up to. They're
/// nobody's: programs may map them, and no frame of them is ever freed or
/// copied, whoever lets go of it.
static PIXELS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Say where they are, before any program maps them.
pub fn set_pixels(phys: u64, size: u64) {
    PIXELS[0].store(phys & !0xFFF, Ordering::Relaxed);
    PIXELS[1].store((phys + size).next_multiple_of(4096), Ordering::Relaxed);
}

fn is_pixels(frame: PhysFrame) -> bool {
    let at = frame.start_address().as_u64();
    at >= PIXELS[0].load(Ordering::Relaxed) && at < PIXELS[1].load(Ordering::Relaxed)
}

fn shares_of(frame: PhysFrame) -> Option<&'static AtomicU8> {
    let index = (frame.start_address().as_u64() / 4096) as usize;
    let base = SHARES.load(Ordering::Relaxed);
    if base == 0 || index >= TRACKED_FRAMES {
        return None;
    }
    Some(unsafe { &*((base as *const AtomicU8).add(index)) })
}

/// Record one more address space mapping `frame`. False if it can't be
/// shared (beyond the table, or the count is full): copy it instead.
pub fn share_frame(frame: PhysFrame) -> bool {
    is_pixels(frame) || shares_of(frame).is_some_and(|count| {
        count.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1)).is_ok()
    })
}

/// Whether `frame` has sharers besides its owner: for a page-cache page,
/// whether some program has it mapped (src/cache.rs won't evict it then).
pub fn frame_is_shared(frame: PhysFrame) -> bool {
    shares_of(frame).is_some_and(|count| count.load(Ordering::Relaxed) > 0)
}

/// One address space lets go of `frame`. True if it was the last one, and
/// the frame should really be freed.
fn unshare_frame(frame: PhysFrame) -> bool {
    !is_pixels(frame) && shares_of(frame).is_none_or(|count| {
        count.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_err()
    })
}

/// The table flags for every page table `fork` builds: always writable
/// and user-accessible, so that a leaf's own flags alone decide what's
/// allowed. (`map_to` would copy the leaf's flags up instead, and a table
/// first created for a read-only page would then stop its other pages
/// ever being made writable.)
pub(crate) fn user_table_flags() -> x86_64::structures::paging::PageTableFlags {
    use x86_64::structures::paging::PageTableFlags;
    PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE
}

/// Another bit in an entry that isn't present: a page of a file, which hasn't
/// been touched yet, or not since it was mapped here. The entry's address says
/// which page of which file (src/mapped.rs), and its other flags are those the
/// page will have. `populate_file_page` turns it into a real page.
pub const FILE_PAGE: x86_64::structures::paging::PageTableFlags =
    x86_64::structures::paging::PageTableFlags::BIT_56;

/// Whether a leaf entry with `flags` is a `FILE_PAGE` marker.
fn file_page(flags: x86_64::structures::paging::PageTableFlags) -> bool {
    !flags.contains(x86_64::structures::paging::PageTableFlags::PRESENT) && flags.contains(FILE_PAGE)
}

/// `entry` is about to go, or its table is: if it's a `FILE_PAGE` marker, the
/// file has one less.
fn forget_file_page(entry: &PageTableEntry) {
    if file_page(entry.flags()) {
        crate::mapped::let_go(entry.addr());
    }
}

/// The flags of a page of a private file mapping: what's written to it stays
/// the program's own.
pub fn private_file(writable: bool, executable: bool) -> x86_64::structures::paging::PageTableFlags {
    use x86_64::structures::paging::PageTableFlags;
    PRIVATE_FILE
        | if writable { COPY_ON_WRITE } else { PageTableFlags::empty() }
        | if executable { PageTableFlags::empty() } else { no_execute() }
}

/// The address space for a `fork` child: a new address space
/// (`new_address_space`) mapping every page the parent program can reach
/// (every page mapped USER_ACCESSIBLE) at the same address, sharing the
/// parent's physical frames rather than copying them. Writable pages
/// become read-only and copy-on-write in both, so whichever process
/// writes to one first gets its own copy then (`resolve_copy_on_write`);
/// pages nobody writes, like program code, stay shared for good. Kernel
/// mappings — shared tables, and the thread's own kernel stack, which is
/// kernel-only — aren't involved; the child gets its own stack mapped
/// separately.
///
/// Changes the parent's page table: call with a different one active (or
/// reload CR3 after), so no stale writable TLB entry survives.
///
/// Returns `None`, with nothing leaked, if physical memory runs out. Pages
/// already marked copy-on-write in the parent stay that way, which is
/// harmless: the first write finds nobody sharing and just makes the page
/// writable again.
pub fn fork_address_space(l4_frame: PhysFrame) -> Option<(PhysFrame, OffsetPageTable<'static>)> {
    use x86_64::structures::paging::{Mapper, Page, PageTableFlags};

    let offset = physical_memory_offset();
    let (child_frame, mut child) = unsafe { new_address_space(offset, &mut GlobalFrameAllocator) };
    let offset_p4_index = usize::from(offset.p4_index());
    let keep = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE
        | COPY_ON_WRITE
        | SHARED_MAPPING
        | INACCESSIBLE
        | MAY_WRITE
        | PRIVATE_FILE
        | GATHERED;

    let ok = walk_user_pages(l4_frame, 4, 0, offset, offset_p4_index, &mut |addr, entry| {
        if past_end(entry.flags()) {
            return map_past_end(child_frame, addr, offset);
        }
        if zero_fill(entry.flags()) {
            return map_marker(child_frame, addr, offset, entry.flags()); // still untouched in both
        }
        if file_page(entry.flags()) {
            crate::mapped::another(entry.addr());
            return map_counted(child_frame, addr, offset, entry.addr(), entry.flags());
        }
        let Ok(parent_frame) = entry.frame() else { return false };
        let mut flags = entry.flags() & keep;
        let shared = share_frame(parent_frame);
        let frame = if shared && flags.contains(SHARED_MAPPING) {
            parent_frame // both keep writing to the same memory
        } else if flags.contains(SHARED_MAPPING) {
            return false; // can't be shared, and a copy would break the sharing
        } else if shared {
            if flags.intersects(PageTableFlags::WRITABLE | COPY_ON_WRITE) {
                flags = (flags - PageTableFlags::WRITABLE) | COPY_ON_WRITE;
                entry.set_flags(flags | (entry.flags() - keep));
            }
            parent_frame
        } else {
            // Can't be shared: an ordinary copy, as fork used to make.
            let Some(frame) = GlobalFrameAllocator.allocate_frame() else { return false };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (offset + parent_frame.start_address().as_u64()).as_ptr::<u8>(),
                    (offset + frame.start_address().as_u64()).as_mut_ptr::<u8>(),
                    4096,
                );
            }
            frame
        };
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(addr));
        let mapped = unsafe {
            child.map_to_with_table_flags(page, frame, flags, user_table_flags(), &mut GlobalFrameAllocator)
        };
        match mapped {
            Ok(flush) => {
                flush.ignore();
                true
            }
            Err(_) => {
                // Gives the share back, or frees the copy.
                unsafe { GlobalFrameAllocator.deallocate_frame(frame) };
                false
            }
        }
    });

    // The process's other threads can't write to those pages any more either.
    // (What they wrote so far, the child has as well: it might have come just
    // before.)
    x86_64::instructions::interrupts::without_interrupts(|| crate::kernel_lock::pause_others(l4_frame));

    if !ok {
        unsafe { free_address_space(child_frame, offset, 0..0, &mut GlobalFrameAllocator) };
        return None;
    }
    Some((child_frame, child))
}

/// Whether the CPU enforces the NO_EXECUTE page-table bit: EFER.NXE is on.
/// Until it is, that bit is reserved, and setting it makes every access
/// to the page fault.
static NO_EXECUTE_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Turn on no-execute enforcement (EFER.NXE), if the CPU has it (CPUID
/// 0x8000_0001, EDX bit 20; every x86-64 CPU since 2004 does). The
/// bootloader already sets NXE for its own mappings, so this mostly
/// records that it's on.
fn enable_no_execute() {
    use x86_64::registers::model_specific::{Efer, EferFlags};
    let extended = core::arch::x86_64::__cpuid(0x8000_0000).eax;
    if extended < 0x8000_0001 || core::arch::x86_64::__cpuid(0x8000_0001).edx & (1 << 20) == 0 {
        return;
    }
    unsafe { Efer::update(|flags| flags.insert(EferFlags::NO_EXECUTE_ENABLE)) };
    NO_EXECUTE_ON.store(true, Ordering::Relaxed);
}

/// NO_EXECUTE, for a page that holds data rather than code (a program's
/// stack, heap, data segment, and `mmap` memory not asked for with
/// PROT_EXEC), so jumping into it faults instead of running whatever was
/// written there. Empty if the CPU doesn't enforce the bit.
pub fn no_execute() -> x86_64::structures::paging::PageTableFlags {
    if NO_EXECUTE_ON.load(Ordering::Relaxed) {
        x86_64::structures::paging::PageTableFlags::NO_EXECUTE
    } else {
        x86_64::structures::paging::PageTableFlags::empty()
    }
}

/// Whether MAP_FIXED may map over the `count` pages from page-aligned
/// `start` in the address space rooted at `l4_frame`: none is in a region
/// the kernel uses, and each is either unmapped or mapped for the program
/// (USER_ACCESSIBLE, PROT_NONE or `PAST_END`). A thread's kernel stack, mapped into the address
/// space without that bit, can't be replaced. With `free_only`, every page
/// must be unmapped (for an address hint, which mustn't replace anything).
/// Same precondition as `map_user_pages`.
pub fn user_pages_replaceable(
    l4_frame: PhysFrame,
    start: u64,
    count: u64,
    free_only: bool,
    physical_memory_offset: VirtAddr,
) -> bool {
    use x86_64::structures::paging::mapper::TranslateResult;
    use x86_64::structures::paging::Translate;

    let mapper = unsafe { OffsetPageTable::new(table_at(l4_frame, physical_memory_offset), physical_memory_offset) };
    (0..count).all(|i| {
        let addr = start + i * 4096;
        let Ok(virt) = VirtAddr::try_new(addr) else { return false };
        if kernel_uses_region(addr, physical_memory_offset) {
            return false;
        }
        match mapper.translate(virt) {
            TranslateResult::Mapped { flags, .. } => !free_only && programs_entry(flags),
            TranslateResult::NotMapped => true,
            TranslateResult::InvalidFrameAddress(_) => false,
        }
    })
}

/// What `protect_user_pages` sets a page to: PROT_NONE (no access at
/// all), or readable, plus writable and executable as asked. Executable
/// implies readable (x86 has no execute-only pages).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Protection {
    pub access: bool,
    pub write: bool,
    pub execute: bool,
}

/// The protection of the program's page at page-aligned `addr` in the address
/// space rooted at `l4_frame`, None if it has none there. Same precondition
/// as `map_user_pages`.
pub fn protection_at(l4_frame: PhysFrame, addr: u64, physical_memory_offset: VirtAddr) -> Option<Protection> {
    use x86_64::structures::paging::PageTableFlags;
    let flags = leaf_entry(l4_frame, addr, physical_memory_offset)?.flags();
    if !programs_page(flags) && !zero_fill(flags) && !file_page(flags) {
        return None;
    }
    Some(Protection {
        access: !flags.contains(INACCESSIBLE),
        write: flags.intersects(PageTableFlags::WRITABLE | COPY_ON_WRITE),
        execute: !flags.contains(PageTableFlags::NO_EXECUTE),
    })
}

/// The first of the program's pages from page-aligned `start` up to `end` in
/// the address space rooted at `l4_frame`. Takes no time for the parts with
/// no page tables. Same precondition as `map_user_pages`.
pub fn next_programs_page(l4_frame: PhysFrame, start: u64, end: u64, physical_memory_offset: VirtAddr) -> Option<u64> {
    let mut found = None;
    walk_range(l4_frame, start, end, physical_memory_offset, &mut |addr, entry| {
        if programs_entry(entry.flags()) {
            found = Some(addr);
        }
        found.is_none()
    });
    found
}

/// mprotect(): set the protection of the `count` pages from page-aligned
/// `start` in the address space rooted at `l4_frame`. All or nothing:
/// OutOfMemory, with nothing changed, if any page isn't mapped for the program
/// (so the kernel's own mappings in that range, like a thread's kernel
/// stack, are never touched), unless `skip_unmapped` (for the stack,
/// whose untouched pages aren't mapped yet). `PAST_END` markers count as
/// mapped and keep no protection of their own.
///
/// - No access (PROT_NONE): the page loses USER_ACCESSIBLE and is marked
///   `INACCESSIBLE`, keeping its frame.
/// - Taking write away clears WRITABLE and copy-on-write alike.
/// - Giving it back to a private page makes it writable, or copy-on-write
///   if another address space or the page cache shares the frame, so the
///   sharing still ends with a copy. A shared page can become writable
///   only if its mapping may be written (`MAY_WRITE`); otherwise AccessDenied.
///
/// Same precondition as `map_user_pages`; the caller's CR3 reload flushes
/// the TLB.
pub fn protect_user_pages(
    l4_frame: PhysFrame,
    start: u64,
    count: u64,
    protection: Protection,
    skip_unmapped: bool,
    physical_memory_offset: VirtAddr,
) -> Result<(), Error> {
    use x86_64::structures::paging::mapper::TranslateResult;
    use x86_64::structures::paging::{Mapper, Page, PageTableFlags, Translate};

    let mut mapper = unsafe { OffsetPageTable::new(table_at(l4_frame, physical_memory_offset), physical_memory_offset) };
    let Protection { access, write, execute } = protection;
    // The new flags for the page at `addr`, or None to leave it alone (an
    // unmapped page, with `skip_unmapped`).
    let new_flags = |mapper: &OffsetPageTable, addr: u64| -> Result<Option<(Page<Size4KiB>, PageTableFlags)>, Error> {
        let virt = VirtAddr::try_new(addr).map_err(|_| Error::OutOfMemory)?;
        let page = Page::<Size4KiB>::from_start_address(virt).map_err(|_| Error::OutOfMemory)?;
        let TranslateResult::Mapped { frame, flags, .. } = mapper.translate(virt) else {
            return if skip_unmapped { Ok(None) } else { Err(Error::OutOfMemory) };
        };
        if past_end(flags) {
            return Ok(None); // part of the mapping, with nothing to protect
        }
        if zero_fill(flags) {
            // Not touched yet: the marker keeps the protection it'll get.
            let mut new = ZERO_FILL;
            if !access {
                new |= INACCESSIBLE | no_execute();
            } else {
                if write {
                    new |= PageTableFlags::WRITABLE;
                }
                if !execute {
                    new |= no_execute();
                }
            }
            return Ok(Some((page, new)));
        }
        if !programs_page(flags) && !file_page(flags) {
            return Err(Error::OutOfMemory);
        }
        let frame = PhysFrame::<Size4KiB>::containing_address(frame.start_address());
        let mut new = flags;
        if !access {
            new = (new - PageTableFlags::USER_ACCESSIBLE - PageTableFlags::WRITABLE - COPY_ON_WRITE) | INACCESSIBLE;
            return Ok(Some((page, new | no_execute())));
        }
        new = (new - INACCESSIBLE) | PageTableFlags::USER_ACCESSIBLE; // (a marker's say nothing until it's present)
        if write {
            if !flags.intersects(PageTableFlags::WRITABLE | COPY_ON_WRITE) {
                new |= if flags.contains(SHARED_MAPPING) {
                    if !flags.contains(MAY_WRITE) {
                        return Err(Error::AccessDenied);
                    }
                    PageTableFlags::WRITABLE // the same frame, written in place
                } else if file_page(flags) || frame_is_shared(frame) {
                    COPY_ON_WRITE // (the frame it'll get is the page cache's)
                } else {
                    PageTableFlags::WRITABLE
                };
            }
        } else {
            new -= PageTableFlags::WRITABLE | COPY_ON_WRITE;
        }
        if execute {
            new -= PageTableFlags::NO_EXECUTE;
        } else {
            new |= no_execute();
        }
        Ok(Some((page, new)))
    };
    // Check every page first, so a failure changes nothing.
    for i in 0..count {
        new_flags(&mapper, start + i * 4096)?;
    }
    let result = (0..count).try_for_each(|i| {
        // In one step: another thread may be writing there for the first time.
        x86_64::instructions::interrupts::without_interrupts(|| {
            if let Some((page, flags)) = new_flags(&mapper, start + i * 4096)? {
                // `ignore`: this table is the caller's; the CR3 reload flushes.
                unsafe { mapper.update_flags(page, flags).map_err(|_| Error::OutOfMemory)?.ignore() };
            }
            Ok(())
        })
    });
    // From here on it's so for the process's other threads as well.
    x86_64::instructions::interrupts::without_interrupts(|| crate::kernel_lock::pause_others(l4_frame));
    result
}

/// The frames of shared mappings (`SHARED_MAPPING`) among the `count`
/// pages from `start` in the address space rooted at `l4_frame`: what
/// `msync` and `munmap` write back, through the page cache. Same
/// precondition as `map_user_pages`.
pub fn shared_frames(l4_frame: PhysFrame, start: u64, count: u64, physical_memory_offset: VirtAddr) -> Vec<PhysFrame> {
    let mut frames = Vec::new();
    let Some(end) = count.checked_mul(4096).and_then(|length| start.checked_add(length)) else { return frames };
    walk_range(l4_frame, start, end, physical_memory_offset, &mut |_, entry| {
        let flags = entry.flags();
        if programs_page(flags) && flags.contains(SHARED_MAPPING) {
            frames.push(PhysFrame::containing_address(entry.addr()));
        }
        true
    });
    frames
}

/// The leaf entry mapping `addr` in the active address space, if every
/// level down to it is present and user-accessible.
fn user_leaf_entry(addr: VirtAddr, offset: VirtAddr) -> Option<&'static mut PageTableEntry> {
    use x86_64::registers::control::Cr3;
    use x86_64::structures::paging::PageTableFlags;

    let (mut frame, _) = Cr3::read();
    let indexes = [addr.p4_index(), addr.p3_index(), addr.p2_index(), addr.p1_index()];
    for (level, &index) in indexes.iter().enumerate() {
        let entry = &mut unsafe { table_at(frame, offset) }[index];
        let flags = entry.flags();
        if !flags.contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE)
            || flags.contains(PageTableFlags::HUGE_PAGE)
        {
            return None;
        }
        if level == 3 {
            return Some(entry);
        }
        frame = entry.frame().ok()?;
    }
    None
}

/// The physical address of `addr` in the active address space, if it's in
/// a shared mapping (`SHARED_MAPPING`): where processes sharing that
/// memory all see the same word, for `futex`.
pub fn shared_physical_address(addr: VirtAddr) -> Option<u64> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let entry = user_leaf_entry(addr, physical_memory_offset())?;
        if !entry.flags().contains(SHARED_MAPPING) {
            return None;
        }
        Some(entry.frame().ok()?.start_address().as_u64() + (addr.as_u64() & 0xfff))
    })
}

/// If `addr` is in a copy-on-write page of the active address space, make
/// it writable for this process: in place if nobody else shares the frame
/// any more, otherwise by copying it to a new frame of its own. Returns
/// false if it isn't a copy-on-write page (a real fault), or if there's no
/// memory left for the copy.
///
/// Called from the page-fault handler, for a write by the program or by
/// the kernel on its behalf, and by `user_range_mapped` before the kernel
/// writes into a program's memory. Runs with interrupts off, so a page's
/// sharers can't change under it.
pub fn resolve_copy_on_write(addr: VirtAddr) -> bool {
    use x86_64::instructions::tlb;
    use x86_64::registers::control::Cr3;
    use x86_64::structures::paging::PageTableFlags;

    x86_64::instructions::interrupts::without_interrupts(|| {
        let offset = physical_memory_offset();
        let Some(entry) = user_leaf_entry(addr, offset) else { return false };
        let flags = entry.flags();
        if !flags.contains(COPY_ON_WRITE) {
            return false;
        }
        let Ok(frame) = entry.frame() else { return false };
        let writable = (flags - COPY_ON_WRITE) | PageTableFlags::WRITABLE;
        let exclusive = shares_of(frame).is_none_or(|count| count.load(Ordering::Relaxed) == 0);
        if exclusive {
            entry.set_flags(writable);
        } else {
            // The frame allocator's free list lives on the heap, which the
            // program's page table doesn't map: allocate under the kernel's.
            // (The kernel stack this runs on is mapped in both.)
            let (active, cr3_flags) = Cr3::read();
            unsafe { Cr3::write(kernel_l4_frame(), cr3_flags) };
            let copy = GlobalFrameAllocator.allocate_frame();
            unsafe { Cr3::write(active, cr3_flags) };
            let Some(copy) = copy else { return false };
            // Other threads go on with the copy too, not with the old one.
            crate::kernel_lock::pause_others(active);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (offset + frame.start_address().as_u64()).as_ptr::<u8>(),
                    (offset + copy.start_address().as_u64()).as_mut_ptr::<u8>(),
                    4096,
                );
            }
            entry.set_addr(copy.start_address(), writable);
            // Others still have it, so this never frees it.
            unshare_frame(frame);
        }
        tlb::flush(addr);
        true
    })
}
