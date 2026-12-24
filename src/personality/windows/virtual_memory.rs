// ============================================================
// personality/windows/virtual_memory.rs
// The memory a Windows program asks for: VirtualAlloc and the others.
//
// Memory comes in two steps. Reserving takes a range of addresses, in units
// of 64 KiB, and nothing else. Committing gives pages in it memory, or
// really the promise of it: a page gets its memory when it's first touched
// (`memory::ZERO_FILL`), as on Linux. Decommitting takes the memory back and
// releasing the range as well, all of it at once.
//
// The ranges are in the process's `Regions`, with the images and the stack,
// so nothing is put where another is. The pages are in its page table.
// ============================================================

use super::{Failure, PAGE_SIZE, is_self, protection_of, protection_value, read_u64, stack_argument, status, write};
use crate::entry::SyscallFrame;
use crate::memory::{self, MMAP_BASE, MMAP_LIMIT, Protection};
use crate::regions::{Region, Regions};
use crate::scheduler::{self, with_kernel_page_table};
use crate::user_copy::user_range_ok;
use alloc::vec::Vec;
use x86_64::structures::paging::PhysFrame;

/// Reserved ranges start at multiples of this.
pub const GRANULARITY: u64 = 0x1_0000;
/// Programs get no addresses below this or from this up.
const LOWEST: u64 = 0x1_0000;
const HIGHEST: u64 = 0x0000_7FFF_FFFF_0000;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const MEM_FREE: u32 = 0x1_0000;
const MEM_PRIVATE: u32 = 0x2_0000;
const MEM_RESET: u32 = 0x8_0000;
/// "As high as possible": only a wish, and it isn't granted.
const MEM_TOP_DOWN: u32 = 0x10_0000;
const MEM_IMAGE: u32 = 0x100_0000;

/// What a program may ask for its own memory: not the two kinds that copy
/// an image's pages when they're written.
fn private_protection(value: u32) -> Result<Protection, Failure> {
    match value {
        0x08 | 0x80 => None,
        value => protection_of(value),
    }
    .ok_or(Failure::Status(status::INVALID_PAGE_PROTECTION))
}

fn page_down(address: u64) -> u64 {
    address & !(PAGE_SIZE - 1)
}

/// The whole pages that `size` bytes from `address` touch.
fn pages_of(address: u64, size: u64) -> Option<(u64, u64)> {
    let end = address.checked_add(size)?.checked_add(PAGE_SIZE - 1)?;
    Some((page_down(address), page_down(end)))
}

/// A process's regions, for one of its threads at a time. Whoever has them may
/// be reading a file into memory, so the others let it go on.
pub fn lock(regions: &spin::Mutex<Regions>) -> spin::MutexGuard<'_, Regions> {
    loop {
        if let Some(guard) = regions.try_lock() {
            return guard;
        }
        scheduler::yield_now();
    }
}

/// Where `size` bytes are free, for whatever has no place of its own to be.
pub fn find_space(table: PhysFrame, regions: &Regions, from: u64, to: u64, size: u64) -> Option<u64> {
    // A place that isn't at such a multiple is refused too, up to the next.
    let mut busy = |start: u64, end: u64| {
        let aligned = start.next_multiple_of(GRANULARITY);
        regions.first_in(start, end).map(|region| region.end).or((aligned != start).then_some(aligned))
    };
    memory::find_free_range(table, from, to, size, memory::physical_memory_offset(), &mut busy)
}

/// Give the pages from `start` to `end` memory, with `protection`. Those that
/// have some keep what's in it. All or nothing.
pub fn commit(table: PhysFrame, start: u64, end: u64, protection: Protection) -> Result<(), Failure> {
    let offset = memory::physical_memory_offset();
    if end - start > memory::memory_stats().0 {
        return Err(Failure::Status(status::COMMITMENT_LIMIT));
    }
    // The runs of pages that are new, to take back if there's no room for
    // the page tables.
    let mut new: Vec<(u64, u64)> = Vec::new();
    let mut some_before = false;
    for page in (start..end).step_by(PAGE_SIZE as usize) {
        if memory::protection_at(table, page, offset).is_some() {
            some_before = true;
            continue;
        }
        if !memory::map_zero_fill(table, page, offset, protection.write, protection.execute) {
            for (start, end) in new {
                memory::unmap_user_pages(table, start, (end - start) / PAGE_SIZE, offset);
            }
            return Err(Failure::Status(status::NO_MEMORY));
        }
        match new.last_mut() {
            Some((_, end)) if *end == page => *end += PAGE_SIZE,
            _ => new.push((page, page + PAGE_SIZE)),
        }
    }
    if some_before || !protection.access {
        memory::protect_user_pages(table, start, (end - start) / PAGE_SIZE, protection, false, offset)?;
    }
    Ok(())
}

/// NtAllocateVirtualMemory(process, &address, zero_bits, &size, type,
/// protection): reserve, commit, or both. An address of 0 leaves the choice
/// to the kernel. What was really taken comes back in both.
pub fn allocate(frame: &SyscallFrame) -> Result<(), Failure> {
    let (address_at, size_at) = (frame.rdx, frame.r9);
    let kind = stack_argument(frame, 0)? as u32;
    let protection_asked = stack_argument(frame, 1)? as u32;
    let (address, size) = (read_u64(address_at)?, read_u64(size_at)?);
    if !is_self(frame.r10) {
        return Err(Failure::Status(status::INVALID_HANDLE));
    }
    if !user_range_ok(address_at, 8, true) || !user_range_ok(size_at, 8, true) {
        return Err(Failure::Status(status::ACCESS_VIOLATION));
    }
    let invalid = Failure::Status(status::INVALID_PARAMETER);
    let known = MEM_COMMIT | MEM_RESERVE | MEM_RESET | MEM_TOP_DOWN;
    let reset = kind & MEM_RESET != 0;
    if size == 0 || kind & !known != 0 || kind & (MEM_COMMIT | MEM_RESERVE | MEM_RESET) == 0 {
        return Err(invalid);
    }
    if reset && kind != MEM_RESET {
        return Err(invalid);
    }
    let protection = private_protection(protection_asked)?;
    let reserve = !reset && (kind & MEM_RESERVE != 0 || address == 0);

    let (mut start, mut end) = pages_of(address, size).ok_or(invalid)?;
    if reserve {
        start &= !(GRANULARITY - 1);
    }
    if end > HIGHEST || (address != 0 && start < LOWEST) || (reset && address == 0) {
        return Err(if address == 0 { Failure::Status(status::NO_MEMORY) } else { invalid });
    }

    with_kernel_page_table(|| {
        let table = scheduler::current_page_table();
        let offset = memory::physical_memory_offset();
        let regions = scheduler::current_regions().ok_or(invalid)?;
        let mut regions = lock(&regions);
        if !reserve {
            let region = regions.around(start, end).ok_or(Failure::Status(status::CONFLICTING_ADDRESSES))?;
            if region.image {
                return Err(Failure::Status(status::ALREADY_COMMITTED));
            }
            if reset {
                // What's in them may be lost, and is.
                memory::discard_user_pages(table, start, (end - start) / PAGE_SIZE, offset);
                return Ok(());
            }
            return commit(table, start, end, protection);
        }

        if address == 0 {
            let length = end - start;
            start = find_space(table, &regions, MMAP_BASE, MMAP_LIMIT, length).ok_or(Failure::Status(status::NO_MEMORY))?;
            end = start + length;
        } else if regions.first_in(start, end).is_some()
            || memory::find_free_range(table, start, end, end - start, offset, &mut |_, _| None) != Some(start)
        {
            return Err(Failure::Status(status::CONFLICTING_ADDRESSES));
        }
        if kind & MEM_COMMIT != 0 {
            commit(table, start, end, protection)?;
        }
        regions.add(Region { start, end, image: false, protection: protection_asked, thread: 0 });
        Ok(())
    })?;
    write(address_at, &start.to_le_bytes())?;
    Ok(write(size_at, &(end - start).to_le_bytes())?)
}

/// NtFreeVirtualMemory(process, &address, &size, type): decommit pages, or
/// release a whole region, with a size of 0 for all of it.
pub fn free(frame: &SyscallFrame) -> Result<(), Failure> {
    let (address_at, size_at, kind) = (frame.rdx, frame.r8, frame.r9 as u32);
    let (address, size) = (read_u64(address_at)?, read_u64(size_at)?);
    if !is_self(frame.r10) {
        return Err(Failure::Status(status::INVALID_HANDLE));
    }
    if !user_range_ok(address_at, 8, true) || !user_range_ok(size_at, 8, true) {
        return Err(Failure::Status(status::ACCESS_VIOLATION));
    }
    if kind != MEM_DECOMMIT && kind != MEM_RELEASE {
        return Err(Failure::Status(status::INVALID_PARAMETER));
    }
    let (start, mut end) = pages_of(address, size).ok_or(Failure::Status(status::INVALID_PARAMETER))?;
    with_kernel_page_table(|| {
        let regions = scheduler::current_regions().ok_or(Failure::Status(status::INVALID_PARAMETER))?;
        let mut regions = lock(&regions);
        let region = regions.at(start).ok_or(Failure::Status(status::MEMORY_NOT_ALLOCATED))?;
        if region.image {
            return Err(Failure::Status(status::INVALID_PARAMETER));
        }
        if size == 0 {
            if start != region.start {
                return Err(Failure::Status(status::FREE_VM_NOT_AT_BASE));
            }
            end = region.end;
        }
        // (Windows can also release part of a region. VirtualFree can't.)
        if end > region.end || (kind == MEM_RELEASE && (start, end) != (region.start, region.end)) {
            return Err(Failure::Status(status::UNABLE_TO_FREE_VM));
        }
        let table = scheduler::current_page_table();
        memory::unmap_user_pages(table, start, (end - start) / PAGE_SIZE, memory::physical_memory_offset());
        if kind == MEM_RELEASE {
            regions.remove(region.start);
        }
        Ok(())
    })?;
    write(address_at, &start.to_le_bytes())?;
    Ok(write(size_at, &(end - start).to_le_bytes())?)
}

/// NtProtectVirtualMemory(process, &address, &size, protection, &old): for
/// the whole pages the range touches. Address and size come back as those
/// pages, and `old` is what the first one's protection was.
pub fn protect(frame: &SyscallFrame) -> Result<(), Failure> {
    let old = stack_argument(frame, 0)?;
    let (address, size) = (read_u64(frame.rdx)?, read_u64(frame.r8)?);
    if !is_self(frame.r10) {
        return Err(Failure::Status(status::INVALID_HANDLE));
    }
    let protection = protection_of(frame.r9 as u32).ok_or(Failure::Status(status::INVALID_PAGE_PROTECTION))?;
    let (start, end) = pages_of(address, size).ok_or(Failure::Status(status::INVALID_PARAMETER))?;
    if size == 0 {
        return Err(Failure::Status(status::INVALID_PARAMETER));
    }
    for (pointer, length) in [(frame.rdx, 8), (frame.r8, 8), (old, 4)] {
        if !user_range_ok(pointer, length, true) {
            return Err(Failure::Status(status::ACCESS_VIOLATION));
        }
    }
    let before = with_kernel_page_table(|| {
        let regions = scheduler::current_regions().ok_or(Failure::Status(status::INVALID_PARAMETER))?;
        let regions = lock(&regions);
        let region = regions.around(start, end).ok_or(Failure::Status(status::CONFLICTING_ADDRESSES))?;
        if !region.image {
            private_protection(frame.r9 as u32)?;
        }
        let table = scheduler::current_page_table();
        let offset = memory::physical_memory_offset();
        let not_committed = Failure::Status(status::NOT_COMMITTED);
        let before = memory::protection_at(table, start, offset).ok_or(not_committed)?;
        memory::protect_user_pages(table, start, (end - start) / PAGE_SIZE, protection, false, offset)
            .map_err(|_| not_committed)?;
        Ok::<_, Failure>(before)
    })?;
    // These may be in the pages just protected, which is the program's own
    // doing, and then it hears of it.
    write(old, &protection_value(before).to_le_bytes())?;
    write(frame.rdx, &start.to_le_bytes())?;
    Ok(write(frame.r8, &(end - start).to_le_bytes())?)
}

/// NtQueryVirtualMemory(process, address, class, buffer, length, &returned):
/// what the page at `address` is, and how far from there it's the same. Only
/// class 0, MEMORY_BASIC_INFORMATION.
pub fn query(frame: &SyscallFrame) -> Result<(), Failure> {
    const SIZE: usize = 48;
    let (address, class, buffer) = (frame.rdx, frame.r8 as u32, frame.r9);
    let (length, returned) = (stack_argument(frame, 0)?, stack_argument(frame, 1)?);
    if !is_self(frame.r10) {
        return Err(Failure::Status(status::INVALID_HANDLE));
    }
    if class != 0 {
        return Err(Failure::Status(status::INVALID_INFO_CLASS));
    }
    if length < SIZE as u64 {
        return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
    }
    if address >= HIGHEST {
        return Err(Failure::Status(status::INVALID_PARAMETER));
    }
    let start = page_down(address);
    let (region, end, committed) = with_kernel_page_table(|| {
        let regions = scheduler::current_regions().ok_or(Failure::Status(status::INVALID_PARAMETER))?;
        let regions = lock(&regions);
        let Some(region) = regions.at(start) else {
            let end = regions.first_in(start, HIGHEST).map_or(HIGHEST, |next| next.start);
            return Ok((None, end, None));
        };
        let table = scheduler::current_page_table();
        let offset = memory::physical_memory_offset();
        let committed = memory::protection_at(table, start, offset);
        let end = match committed {
            // To the first page with memory, skipping what has no page
            // tables: a region may be far bigger than what's used of it.
            None => memory::next_programs_page(table, start, region.end, offset).unwrap_or(region.end),
            Some(protection) => (start..region.end)
                .step_by(PAGE_SIZE as usize)
                .find(|&page| memory::protection_at(table, page, offset) != Some(protection))
                .unwrap_or(region.end),
        };
        Ok::<_, Failure>((Some(region), end, committed))
    })?;

    let mut out = [0; SIZE];
    let mut put = |at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    let (state, protection) = match (&region, committed) {
        (None, _) => (MEM_FREE, 0x01), // PAGE_NOACCESS
        (_, None) => (MEM_RESERVE, 0),
        (_, Some(protection)) => (MEM_COMMIT, protection_value(protection)),
    };
    put(0, &start.to_le_bytes()); // BaseAddress
    if let Some(region) = region {
        put(8, &region.start.to_le_bytes()); // AllocationBase
        put(16, &region.protection.to_le_bytes()); // AllocationProtect
        put(40, &if region.image { MEM_IMAGE } else { MEM_PRIVATE }.to_le_bytes()); // Type
    }
    put(24, &(end - start).to_le_bytes()); // RegionSize
    put(32, &state.to_le_bytes()); // State
    put(36, &protection.to_le_bytes()); // Protect
    write(buffer, &out)?;
    if returned != 0 {
        write(returned, &(SIZE as u64).to_le_bytes())?;
    }
    Ok(())
}
