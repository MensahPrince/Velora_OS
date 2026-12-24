// ============================================================
// personality/windows/pe.rs
// Windows' program files (PE, "Portable Executable"): .exe and .dll alike.
//
// The kernel only puts one in memory: its headers, then each section where
// the headers say, with that section's protection. It never looks at what
// the program imports, and never changes a byte of it. Finding the DLLs,
// connecting them, and correcting addresses in an image that couldn't have
// the place it was made for are all ntdll's work, in the program's own
// address space (ntdll's loader.rs), where a malformed file can hurt
// nobody else.
//
// Offsets and constants are from Microsoft's published PE format.
// tests/windows.rs tests this.
// ============================================================

use crate::elf::{self, ElfFile};
use crate::error::Error;
use crate::memory;
use crate::regions::{Region, Regions};
use x86_64::VirtAddr;
use x86_64::structures::paging::{OffsetPageTable, PhysFrame};

use super::virtual_memory::{GRANULARITY, find_space};

const PAGE_SIZE: u64 = 4096;
/// The protection Windows says an image has as a whole:
/// PAGE_EXECUTE_WRITECOPY.
const IMAGE_PROTECTION: u32 = 0x80;
/// The biggest image taken. (The format's own limit is 4 GiB.)
const MAX_IMAGE: u64 = 1 << 30;

const MACHINE_AMD64: u16 = 0x8664;
const PE32_PLUS: u16 = 0x20B;
const RELOCATIONS_STRIPPED: u16 = 0x0001;
const EXECUTABLE_IMAGE: u16 = 0x0002;
const IS_DLL: u16 = 0x2000;
const SECTION_EXECUTE: u32 = 0x2000_0000;
const SECTION_WRITE: u32 = 0x8000_0000;

/// Where images can go: not in the first 64 KiB, and below the blocks the
/// kernel makes for each process (see mod.rs).
const LOWEST: u64 = 0x1_0000;
pub const HIGHEST: u64 = 0x0000_7F80_0000_0000;
/// Where one goes that can't have the place it was made for.
const ELSEWHERE: u64 = 0x0000_7000_0000_0000;

/// What the headers say.
pub struct Image {
    pub is_dll: bool,
    can_move: bool,
    preferred: u64,
    /// Offset of its first instruction, 0 for none.
    entry: u64,
    /// In memory, in whole pages.
    size: u64,
    headers: u64,
    sections: alloc::vec::Vec<Section>,
}

#[derive(Clone, Copy)]
struct Section {
    /// From the start of the image, and how much of memory it takes, in
    /// whole pages.
    at: u64,
    size: u64,
    /// Which bytes of the file are at its start. The rest is zeros.
    file_at: u64,
    file_size: u64,
    writable: bool,
    executable: bool,
}

/// Where an image ended up.
pub struct Mapped {
    pub base: u64,
    /// Its first instruction's address, or 0.
    pub entry: u64,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

fn page_up(value: u64) -> u64 {
    (value + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

/// Read and check the headers. NotAProgram for whatever isn't a 64-bit
/// x86 image: a DOS program, a 32-bit one, or a damaged file.
pub fn read(file: &ElfFile) -> Result<Image, Error> {
    parse(file).ok_or(Error::NotAProgram)
}

fn parse(file: &ElfFile) -> Option<Image> {
    let dos = file.header();
    if !dos.starts_with(b"MZ") {
        return None;
    }
    let pe = u32_at(dos, 0x3C)? as u64;
    // "PE\0\0", then the 20-byte file header.
    let head = file.read_vec(pe, 24)?;
    if &head[..4] != b"PE\0\0" || u16_at(&head, 4)? != MACHINE_AMD64 {
        return None;
    }
    let section_count = u16_at(&head, 6)? as usize;
    let optional_size = u16_at(&head, 20)? as usize;
    let kind = u16_at(&head, 22)?;
    // The fixed part of a 64-bit optional header is 112 bytes. Windows
    // takes 96 sections at most.
    if kind & EXECUTABLE_IMAGE == 0 || optional_size < 112 || section_count == 0 || section_count > 96 {
        return None;
    }
    let optional = file.read_vec(pe + 24, optional_size)?;
    if u16_at(&optional, 0)? != PE32_PLUS {
        return None;
    }
    let entry = u32_at(&optional, 16)? as u64;
    let preferred = u64_at(&optional, 24)?;
    let alignment = u32_at(&optional, 32)? as u64;
    let size = page_up(u32_at(&optional, 56)? as u64);
    let headers = u32_at(&optional, 60)? as u64;
    // Sections that share a page can't each have their own protection.
    if !alignment.is_power_of_two() || alignment < PAGE_SIZE || preferred % GRANULARITY != 0 {
        return None;
    }
    if size == 0 || size > MAX_IMAGE || entry >= size || headers > size || headers > file.size() {
        return None;
    }

    let table = file.read_vec(pe + 24 + optional_size as u64, section_count * 40)?;
    let mut sections = alloc::vec::Vec::with_capacity(section_count);
    // Each starts after the one before it, the first after the headers.
    let mut free = page_up(headers);
    for header in table.chunks_exact(40) {
        let raw_size = u32_at(header, 16)? as u64;
        // Rounded down to a disk sector, as Windows reads it.
        let file_at = u32_at(header, 20)? as u64 & !511;
        let virtual_size = match u32_at(header, 8)? as u64 {
            0 => raw_size,
            size => size,
        };
        let at = u32_at(header, 12)? as u64;
        let flags = u32_at(header, 36)?;
        let end = page_up(at + virtual_size);
        if at % PAGE_SIZE != 0 || at < free || end > size {
            return None;
        }
        free = end;
        // The file's part is padded, so it can be longer than the section.
        let file_size = if u32_at(header, 20)? == 0 { 0 } else { raw_size.min(end - at) };
        if file_at + file_size > file.size() {
            return None;
        }
        sections.push(Section {
            at,
            size: end - at,
            file_at,
            file_size,
            writable: flags & SECTION_WRITE != 0,
            executable: flags & SECTION_EXECUTE != 0,
        });
    }
    Some(Image {
        is_dll: kind & IS_DLL != 0,
        can_move: kind & RELOCATIONS_STRIPPED == 0,
        preferred,
        entry,
        size,
        headers,
        sections,
    })
}

/// Map `image`, read from `file`, into the address space rooted at `table`:
/// where it asks to be, or if that's taken, somewhere else, provided it can
/// be moved (ntdll then corrects the addresses in it). All of it or none. It
/// becomes one of `regions`.
///
/// The kernel's page table must be active; the switch back to the program's
/// flushes the TLB.
pub fn map(file: &ElfFile, image: &Image, table: PhysFrame, regions: &mut Regions) -> Result<Mapped, Error> {
    let offset = memory::physical_memory_offset();
    let pages = image.size / PAGE_SIZE;
    // As for an ELF program: not more than all of memory.
    if image.size > memory::memory_stats().0 {
        return Err(Error::OutOfMemory);
    }
    let fits = image.preferred >= LOWEST
        && image.preferred.checked_add(image.size).is_some_and(|end| end <= HIGHEST && regions.first_in(image.preferred, end).is_none());
    let base = if fits && memory::user_pages_replaceable(table, image.preferred, pages, true, offset) {
        image.preferred
    } else if image.can_move {
        find_space(table, regions, ELSEWHERE, HIGHEST, image.size).ok_or(Error::OutOfMemory)?
    } else {
        return Err(Error::NotAProgram);
    };

    let mut mapper = unsafe { memory::mapper_for(table, offset) };
    if let Err(error) = map_at(file, image, base, table, &mut mapper, offset) {
        memory::unmap_user_pages(table, base, pages, offset);
        return Err(error);
    }
    regions.add(Region { start: base, end: base + image.size, image: true, protection: IMAGE_PROTECTION, thread: 0 });
    Ok(Mapped { base, entry: if image.entry == 0 { 0 } else { base + image.entry } })
}

fn map_at(file: &ElfFile, image: &Image, base: u64, table: PhysFrame, mapper: &mut OffsetPageTable, offset: VirtAddr) -> Result<(), Error> {
    let allocator = &mut memory::GlobalFrameAllocator;
    elf::map_segment(mapper, offset, allocator, &[], base, image.headers, false, false)?;
    elf::copy_segment(file, 0, image.headers, base, mapper, offset)?;
    for section in &image.sections {
        let start = base + section.at;
        // Frames for the pages the file has bytes for; the others get theirs
        // when they're touched.
        let filled = page_up(section.file_size);
        elf::map_segment(mapper, offset, allocator, &[], start, filled, section.writable, section.executable)?;
        elf::copy_segment(file, section.file_at, section.file_size, start, mapper, offset)?;
        for page in (start + filled..start + section.size).step_by(PAGE_SIZE as usize) {
            if !memory::map_zero_fill(table, page, offset, section.writable, section.executable) {
                return Err(Error::OutOfMemory);
            }
        }
    }
    Ok(())
}
