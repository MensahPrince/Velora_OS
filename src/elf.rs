// ============================================================
// elf.rs
// A minimal ELF64 loader: parses just enough of the format (the file
// header and PT_LOAD program headers) to map a static, non-PIE executable
// into a fresh, isolated address space and hand back where to start
// running it.
//
// Handles what an ordinary statically linked Linux executable needs:
// PT_LOAD segments at fixed addresses that needn't be page-aligned (only
// congruent with their file offset, which is all the ELF spec promises),
// zero-filled BSS, two segments sharing a page, and the initial stack
// layout the Linux x86-64 ABI defines (argc, argv, envp, auxv) that a C
// library's startup code reads. Velora's own assembly programs are loaded
// the same way; they just ignore that stack and take their argument bytes
// in RDI/RSI instead.
//
// Segments without PF_X are mapped no-execute, and so is the stack,
// unless PT_GNU_STACK asks for an executable one (or there is no
// PT_GNU_STACK, which on Linux means the program predates it and may run
// code on its stack). Position-independent programs (ET_DYN) load at
// PIE_BASE, and a program's PT_INTERP interpreter (musl's dynamic linker)
// at INTERPRETER_BASE; neither is relocated here: static-PIE startup code
// and the dynamic linker relocate themselves. No section headers.
// ============================================================

use crate::memory;
use x86_64::{
    VirtAddr,
    structures::paging::{
        FrameAllocator, FrameDeallocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame,
        Size4KiB, Translate,
    },
};

const EI_MAG: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 0x3e;
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_W: u32 = 0x2;
const PF_X: u32 = 0x1;
const PT_GNU_STACK: u32 = 0x6474_e551;

const PAGE_SIZE: u64 = 4096;
/// The loaded binary's user stack: just below `STACK_END`, near the top of
/// the user half of the address space, well away from the program and its
/// heap (which grows up from the program's end, see `LoadedElf::brk_start`).
/// `STACK_INITIAL` of it is mapped at the start, as Linux's
/// `setup_arg_pages` maps 128 KiB (the arguments and environment come out
/// of it too). Below that it grows a page at a time, on a fault or when a
/// syscall is handed a buffer there (`memory::populate_stack_page`), down
/// to `STACK_LIMIT` below `STACK_END`, Linux's default RLIMIT_STACK.
/// Past that, touching it faults and the program dies of SIGSEGV.
const STACK_INITIAL: u64 = 32 * PAGE_SIZE;
pub const STACK_LIMIT: u64 = 8 << 20;
pub const STACK_END: u64 = 0x0000_7FFF_FFFF_0000;
/// Lowest address a program's segments may reach: everything from here up
/// to the stack is left for its heap and `mmap` regions (src/linux.rs).
const PROGRAM_LIMIT: u64 = 0x0000_7F80_0000_0000;
/// One past the highest address a program can map anything at: the top of
/// the user half (the stack and argument page included).
pub const USER_LIMIT: u64 = 0x0000_8000_0000_0000;

/// Where a position-independent program (ET_DYN: static-PIE, or PIE with
/// an interpreter) is loaded, as Linux's 0x5555_5555_4000 without its
/// randomisation: well above the kernel heap, below the `mmap` region
/// (src/linux.rs), with room for its heap to grow between.
const PIE_BASE: u64 = 0x0000_5555_5555_0000;
/// Where a dynamic program's interpreter (PT_INTERP, musl's
/// `ld-musl-x86_64.so.1`) is loaded: above the `mmap` region, below the
/// stack. The program itself must end below it.
pub const INTERPRETER_BASE: u64 = 0x0000_7F40_0000_0000;
/// The most an interpreter may span. musl's is under 1 MiB.
const INTERPRETER_SPAN: u64 = 0x10_0000_0000;

// Auxiliary vector keys (see `getauxval(3)`), the ones a static C program's
// startup code looks at.
const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_FLAGS: u64 = 8;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
/// Where `args` (see `load`) ends up in the new address space: one more
/// page, right above the stack page. Always mapped, even for an empty
/// `args` — one page is far more than `syscall::sys_spawn`'s own cap on
/// how many argument bytes it'll ever copy in, so there's no real cost to
/// not special-casing the empty case.
const ARGS_SIZE: u64 = PAGE_SIZE;

/// Everything needed to actually run a loaded ELF binary.
pub struct LoadedElf {
    /// The L4 frame for this binary's own address space — load into CR3
    /// (via `scheduler::spawn_isolated`) to run it.
    pub page_table: PhysFrame,
    pub entry: VirtAddr,
    /// The initial RSP: pointing at `argc`, with argv, envp and the
    /// auxiliary vector above it, as the Linux x86-64 ABI lays out.
    pub stack_top: VirtAddr,
    /// Where `load`'s own `args` ended up in the new address space, and
    /// how many bytes of it are actually meaningful — handed to the new
    /// thread as RDI/RSI at its very first instruction (see
    /// `userspace::enter_ring3`), a separate convention from the RDI/RSI/
    /// RDX/RCX one `int 0x80` uses once the program starts making
    /// syscalls of its own.
    pub args_ptr: VirtAddr,
    pub args_len: u64,
    /// Where the program's heap starts: the first page boundary above its
    /// highest segment. `brk` (src/linux.rs) grows the heap up from here.
    pub brk_start: u64,
}

/// Read a little-endian integer at `base + offset` — `None` if that range
/// falls outside `bytes` at all, computed via `checked_add` rather than
/// plain `+` so a `base`/`offset` combination near `usize::MAX` (fully
/// attacker-controlled: `base` is usually a program-header offset read
/// straight out of the file) fails cleanly instead of overflowing.
fn read_u16(bytes: &[u8], base: usize, offset: usize) -> Option<u16> {
    let start = base.checked_add(offset)?;
    let end = start.checked_add(2)?;
    Some(u16::from_le_bytes(bytes.get(start..end)?.try_into().ok()?))
}
fn read_u32(bytes: &[u8], base: usize, offset: usize) -> Option<u32> {
    let start = base.checked_add(offset)?;
    let end = start.checked_add(4)?;
    Some(u32::from_le_bytes(bytes.get(start..end)?.try_into().ok()?))
}
fn read_u64(bytes: &[u8], base: usize, offset: usize) -> Option<u64> {
    let start = base.checked_add(offset)?;
    let end = start.checked_add(8)?;
    Some(u64::from_le_bytes(bytes.get(start..end)?.try_into().ok()?))
}

/// `path` becomes `argv[0]`; `args` is split on spaces into the rest of
/// argv, and is also copied in verbatim for Velora's own programs, which
/// take it in RDI/RSI (see `LoadedElf::args_ptr`).
///
/// Parse `bytes` as an ELF64 executable, build a fresh address space for
/// it (`memory::new_address_space`), map each PT_LOAD segment and a user
/// stack into it, and return what's needed to actually run it plus the
/// mapper for that new address space — the caller still needs that to
/// call `scheduler::spawn_isolated`/`spawn_user`, which shares the running
/// thread's own kernel stack into it.
///
/// Returns `None` — never panics — on anything that doesn't look like a
/// well-formed ELF64 x86-64 executable this loader can actually handle
/// (too short, bad magic, wrong class/endianness/machine/type, a
/// truncated or out-of-range program header table, a segment vaddr that
/// isn't page-aligned or overflows the address space, ...). This used to
/// be a set of `assert!`s — an accepted shortcut while the only ELF this
/// kernel ever loaded was one it built itself (`userspace::build_test_elf`)
/// or `disk/echo.s`, both trusted by construction. `syscall::sys_spawn`
/// changed that: it can hand this an arbitrary file a ring-3 program named
/// by path, and a malformed one panicking the entire kernel over one
/// process's bad choice of file is exactly the class of bug this kernel
/// spent real effort closing elsewhere (see `fs::read_file`,
/// `syscall::copy_from_user`) — this loader needed the same treatment.
///
/// On failure, whatever `memory::new_address_space` (and any segment
/// already mapped before the failure) allocated is freed back
/// (`memory::free_address_space`) rather than leaked — this address space
/// never got far enough to have anything shared into it the way
/// `scheduler::spawn_user` eventually would, so there's nothing to
/// preserve.
/// What a Linux program finds on its stack at startup: its arguments
/// (`argv`, starting with the program's own name) and environment
/// (`envp`, `NAME=value` strings).
pub struct StartInfo<'a> {
    pub argv: &'a [&'a [u8]],
    pub envp: &'a [&'a [u8]],
}

/// The ELF type (ET_EXEC or ET_DYN) of an x86-64 ELF64 file this loader
/// accepts, or `None`.
fn elf_type(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 64 || bytes[0..4] != EI_MAG || bytes[4] != ELFCLASS64 || bytes[5] != ELFDATA2LSB {
        return None;
    }
    let kind = read_u16(bytes, 0, 16)?;
    if (kind != ET_EXEC && kind != ET_DYN) || read_u16(bytes, 0, 18)? != EM_X86_64 {
        return None;
    }
    Some(kind)
}

/// The interpreter a dynamically linked program names (its PT_INTERP
/// segment, e.g. `/lib/ld-musl-x86_64.so.1`), for the caller to read and
/// hand to `load`. `None` for a static program, or a malformed name.
pub fn interpreter_path(bytes: &[u8]) -> Option<&str> {
    elf_type(bytes)?;
    let phoff = read_u64(bytes, 0, 32)? as usize;
    let phentsize = read_u16(bytes, 0, 54)? as usize;
    let phnum = read_u16(bytes, 0, 56)? as usize;
    for i in 0..phnum {
        let ph = phoff.checked_add(i.checked_mul(phentsize)?)?;
        if read_u32(bytes, ph, 0)? != PT_INTERP {
            continue;
        }
        let offset = read_u64(bytes, ph, 8)? as usize;
        let size = read_u64(bytes, ph, 32)? as usize;
        let name = bytes.get(offset..offset.checked_add(size)?)?;
        let name = name.split(|&b| b == 0).next()?;
        return core::str::from_utf8(name).ok().filter(|n| !n.is_empty() && n.len() < 256);
    }
    None
}

pub fn load(
    bytes: &[u8],
    interpreter: Option<&[u8]>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut (impl FrameAllocator<Size4KiB> + FrameDeallocator<Size4KiB>),
    args: &[u8],
    start: &StartInfo,
) -> Option<(OffsetPageTable<'static>, LoadedElf)> {
    elf_type(bytes)?;
    // An interpreter is a shared object (musl's is its libc.so), loaded at
    // its own base; one that names an interpreter itself isn't supported.
    if let Some(interpreter) = interpreter {
        if elf_type(interpreter)? != ET_DYN || interpreter_path(interpreter).is_some() {
            return None;
        }
    }

    let (l4_frame, mut mapper) =
        unsafe { memory::new_address_space(physical_memory_offset, frame_allocator) };

    match load_segments_and_stack(bytes, interpreter, &mut mapper, physical_memory_offset, frame_allocator, args, start) {
        Some((entry, stack_top, args_ptr, args_len, brk_start)) => Some((
            mapper,
            LoadedElf {
                page_table: l4_frame,
                entry,
                stack_top,
                args_ptr,
                args_len,
                brk_start,
            },
        )),
        None => {
            unsafe { memory::free_address_space(l4_frame, physical_memory_offset, 0..0, frame_allocator) };
            None
        }
    }
}

/// The part of `load` that can fail partway through, once the fixed ELF
/// header is already validated and `new_address_space` has already built
/// a fresh (so far empty) address space for it — pulled out on its own so
/// `load` can free that address space on failure (`mapper` may already
/// have some segments mapped into it from earlier iterations) instead of
/// leaking it.
fn load_segments_and_stack(
    bytes: &[u8],
    interpreter: Option<&[u8]>,
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    args: &[u8],
    start: &StartInfo,
) -> Option<(VirtAddr, VirtAddr, VirtAddr, u64, u64)> {
    // A position-independent program goes at PIE_BASE; a fixed-address
    // one where it says. Either must end below the interpreter, if any.
    let base = if elf_type(bytes)? == ET_DYN { PIE_BASE } else { 0 };
    let limit = if interpreter.is_some() { INTERPRETER_BASE } else { PROGRAM_LIMIT };
    let program = map_image(bytes, base, limit, mapper, physical_memory_offset, frame_allocator)?;
    let (entry, interpreter_base) = match interpreter {
        Some(interpreter) => {
            let image = map_image(
                interpreter,
                INTERPRETER_BASE,
                INTERPRETER_BASE + INTERPRETER_SPAN,
                mapper,
                physical_memory_offset,
                frame_allocator,
            )?;
            (image.entry, INTERPRETER_BASE)
        }
        None => (program.entry, 0),
    };
    let phdr_vaddr = program.phdr;
    let phentsize = program.phentsize;
    let phnum = program.phnum;
    let executable_stack = program.executable_stack;
    // The heap follows the program itself, not its interpreter.
    let brk_start = align_up(program.highest, PAGE_SIZE)?;

    let stack_end = STACK_END;
    let stack_bottom = stack_end - STACK_INITIAL;
    map_segment(mapper, physical_memory_offset, frame_allocator, &[], stack_bottom, STACK_INITIAL, true, executable_stack)?;
    let entry = VirtAddr::try_new(entry).ok()?;

    // Right above the stack, not sharing it: Velora's own programs read
    // their argument bytes from here (RDI/RSI at entry). Not writable:
    // nothing needs to mutate them.
    let args_bottom = stack_end;
    map_segment(mapper, physical_memory_offset, frame_allocator, args, args_bottom, ARGS_SIZE, false, false)?;
    let args_ptr = VirtAddr::try_new(args_bottom).ok()?;

    let auxv = [
        (AT_PHDR, phdr_vaddr),
        (AT_PHENT, phentsize as u64),
        (AT_PHNUM, phnum as u64),
        (AT_PAGESZ, PAGE_SIZE),
        // The program's own entry: the interpreter jumps there once it's
        // done. Static programs start there directly.
        (AT_ENTRY, program.entry),
        (AT_BASE, interpreter_base),
        (AT_FLAGS, 0),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_SECURE, 0),
    ];
    let stack_top =
        build_initial_stack(mapper, physical_memory_offset, stack_end, start, &auxv)?;

    Some((entry, stack_top, args_ptr, args.len() as u64, brk_start))
}

/// What `map_image` found while mapping one ELF file, at its load base.
struct Image {
    entry: u64,
    /// Where its program headers are in memory, for AT_PHDR (0 if they
    /// aren't loaded at all).
    phdr: u64,
    phentsize: u64,
    phnum: u64,
    /// One past its highest mapped byte.
    highest: u64,
    /// Its PT_GNU_STACK's PF_X (true without one: see the top of this file).
    executable_stack: bool,
}

/// Map every PT_LOAD segment of `bytes` at `base` plus its p_vaddr: a
/// program (`base` 0 for ET_EXEC) or an interpreter. Everything has to end
/// at or below `limit`.
fn map_image(
    bytes: &[u8],
    base: u64,
    limit: u64,
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Option<Image> {
    let entry = base.checked_add(read_u64(bytes, 0, 24)?)?;
    let phoff = read_u64(bytes, 0, 32)?;
    let phentsize = read_u16(bytes, 0, 54)? as usize;
    let phnum = read_u16(bytes, 0, 56)? as usize;

    let mut highest = 0u64;
    // Where the program headers themselves end up in memory, for AT_PHDR:
    // from PT_PHDR if there is one, otherwise worked out from whichever
    // PT_LOAD segment's file range covers them.
    let mut phdr = None;
    let mut executable_stack = true; // until a PT_GNU_STACK says otherwise

    for i in 0..phnum {
        let ph = (phoff as usize).checked_add(i.checked_mul(phentsize)?)?;
        let p_type = read_u32(bytes, ph, 0)?;
        let p_offset = read_u64(bytes, ph, 8)?;
        let p_vaddr = read_u64(bytes, ph, 16)?;
        if p_type == PT_PHDR {
            phdr = Some(base.checked_add(p_vaddr)?);
        }
        if p_type == PT_GNU_STACK {
            executable_stack = read_u32(bytes, ph, 4)? & PF_X != 0;
        }
        if p_type != PT_LOAD {
            continue;
        }
        let p_flags = read_u32(bytes, ph, 4)?;
        let p_filesz = read_u64(bytes, ph, 32)?;
        let p_memsz = read_u64(bytes, ph, 40)?;
        if p_filesz > p_memsz {
            return None;
        }
        let vaddr = base.checked_add(p_vaddr)?;
        let end = vaddr.checked_add(p_memsz)?;
        if vaddr < base || end > limit {
            return None;
        }

        let writable = p_flags & PF_W != 0;
        let executable = p_flags & PF_X != 0;
        let file_end = (p_offset as usize).checked_add(p_filesz as usize)?;
        let file_bytes = bytes.get(p_offset as usize..file_end)?;
        map_segment(mapper, physical_memory_offset, frame_allocator, file_bytes, vaddr, p_memsz, writable, executable)?;

        if phdr.is_none() && p_offset <= phoff && phoff < p_offset + p_filesz {
            phdr = Some(vaddr + (phoff - p_offset));
        }
        highest = highest.max(end);
    }
    if highest == 0 {
        return None; // nothing to run
    }
    Some(Image {
        entry,
        phdr: phdr.unwrap_or(0),
        phentsize: phentsize as u64,
        phnum: phnum as u64,
        highest,
        executable_stack,
    })
}

/// Lay out the initial process stack the way the Linux x86-64 ABI (and so
/// every C library's `_start`) expects, ending just below `stack_end`, and
/// return the initial RSP. From that address upward:
///
/// ```text
///   argc
///   argv[0] .. argv[argc-1], NULL
///   NULL                         (an empty environment)
///   auxv pairs ..., AT_RANDOM, AT_NULL
///   ... padding ...
///   the argv strings, and AT_RANDOM's 16 bytes
/// ```
///
/// RSP is 16-byte aligned, as the ABI requires at process entry.
fn build_initial_stack(
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    stack_end: u64,
    start: &StartInfo,
    auxv: &[(u64, u64)],
) -> Option<VirtAddr> {
    use alloc::vec::Vec;

    // Strings first, at the very top: the arguments, then the
    // environment.
    let mut strings: Vec<u8> = Vec::new();
    let mut arg_offsets: Vec<usize> = Vec::new();
    let mut env_offsets: Vec<usize> = Vec::new();
    for (list, offsets) in [(start.argv, &mut arg_offsets), (start.envp, &mut env_offsets)] {
        for word in list {
            offsets.push(strings.len());
            strings.extend_from_slice(word);
            strings.push(0);
        }
    }
    let random_offset = strings.len();
    strings.extend_from_slice(&random_bytes());

    let strings_start = (stack_end.checked_sub(strings.len() as u64)?) & !15;

    let mut vector: Vec<u64> = Vec::new();
    vector.push(arg_offsets.len() as u64); // argc
    for offset in &arg_offsets {
        vector.push(strings_start + *offset as u64);
    }
    vector.push(0); // end of argv
    for offset in &env_offsets {
        vector.push(strings_start + *offset as u64);
    }
    vector.push(0); // end of envp
    for &(key, value) in auxv {
        vector.push(key);
        vector.push(value);
    }
    vector.push(AT_RANDOM);
    vector.push(strings_start + random_offset as u64);
    vector.push(AT_NULL);
    vector.push(0);

    let vector_bytes: Vec<u8> = vector.iter().flat_map(|word| word.to_le_bytes()).collect();
    let rsp = (strings_start.checked_sub(vector_bytes.len() as u64)?) & !15;
    if rsp < stack_end - STACK_INITIAL {
        return None; // arguments too large for the stack
    }

    write_user(mapper, physical_memory_offset, strings_start, &strings)?;
    write_user(mapper, physical_memory_offset, rsp, &vector_bytes)?;
    VirtAddr::try_new(rsp).ok()
}

/// 16 bytes for AT_RANDOM, which C libraries use to seed stack-protector
/// canaries and pointer mangling. From the CPU's timestamp counter, so not
/// secure, but different every run, which is all anything here relies on.
fn random_bytes() -> [u8; 16] {
    let mut state = unsafe { core::arch::x86_64::_rdtsc() } | 1;
    let mut out = [0u8; 16];
    for chunk in out.chunks_exact_mut(8) {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    out
}

/// Copy `data` into the (not yet active) address space behind `mapper`,
/// starting at user virtual address `vaddr`, through the physical-memory-
/// offset alias. Every page touched must already be mapped.
fn write_user(
    mapper: &OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    vaddr: u64,
    data: &[u8],
) -> Option<()> {
    use x86_64::structures::paging::Translate;

    let mut done = 0usize;
    while done < data.len() {
        let addr = vaddr.checked_add(done as u64)?;
        let phys = mapper.translate_addr(VirtAddr::try_new(addr).ok()?)?;
        let in_page = (PAGE_SIZE - addr % PAGE_SIZE) as usize;
        let count = in_page.min(data.len() - done);
        let dst = (physical_memory_offset + phys.as_u64()).as_mut_ptr::<u8>();
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(done), dst, count) };
        done += count;
    }
    Some(())
}

fn align_up(addr: u64, align: u64) -> Option<u64> {
    Some(addr.checked_add(align - 1)? & !(align - 1))
}

/// Map the pages covering `[vaddr, vaddr + mem_size)`, copy `file_bytes`
/// in at `vaddr`, and leave the rest zero — the standard ELF PT_LOAD
/// behavior, where `p_memsz >= p_filesz` and the difference (typically a
/// segment's BSS) reads as zero. Also used (with `file_bytes` empty) for
/// the plain, zeroed stack.
///
/// `vaddr` needn't be page-aligned. A page another segment already mapped
/// (linkers routinely start one segment in the same page the previous one
/// ends in) is reused rather than mapped twice, and made writable if
/// either segment needs it.
///
/// `None` — not a panic — if the range overflows, reaches the
/// non-canonical hole (bit 47 must be clear), touches a 2 MiB region the
/// kernel itself uses (`memory::kernel_uses_region`: mapping there would
/// write into page tables every address space shares), or runs out of
/// memory.
fn map_segment(
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    file_bytes: &[u8],
    vaddr: u64,
    mem_size: u64,
    writable: bool,
    executable: bool,
) -> Option<()> {
    if mem_size == 0 {
        return Some(());
    }
    let last_byte = vaddr.checked_add(mem_size)?.checked_sub(1)?;
    if last_byte >= 0x0000_8000_0000_0000 {
        return None;
    }

    let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if writable {
        flags |= PageTableFlags::WRITABLE;
    }
    if !executable {
        flags |= memory::no_execute();
    }

    let start_page = Page::<Size4KiB>::containing_address(VirtAddr::try_new(vaddr).ok()?);
    let end_page = Page::<Size4KiB>::containing_address(VirtAddr::try_new(last_byte).ok()?);

    for page in Page::range_inclusive(start_page, end_page) {
        let page_addr = page.start_address().as_u64();
        if memory::kernel_uses_region(page_addr, physical_memory_offset) {
            return None;
        }
        match mapper.translate_page(page) {
            Ok(_) => {
                // Already mapped by an earlier segment sharing this page:
                // it gets whatever either segment needs.
                if writable || executable {
                    let existing = mapper.translate(page.start_address());
                    if let x86_64::structures::paging::mapper::TranslateResult::Mapped { flags: old, .. } = existing {
                        let mut new = old;
                        if writable {
                            new |= PageTableFlags::WRITABLE;
                        }
                        if executable {
                            new -= PageTableFlags::NO_EXECUTE;
                        }
                        unsafe { mapper.update_flags(page, new).ok()?.ignore() };
                    }
                }
            }
            Err(_) => {
                let frame = frame_allocator.allocate_frame()?;
                // Zeroed through the physical-offset alias, not through
                // `page`'s own address: this table isn't the active one yet.
                let dst = (physical_memory_offset + frame.start_address().as_u64()).as_mut_ptr::<u8>();
                unsafe { core::ptr::write_bytes(dst, 0, PAGE_SIZE as usize) };
                // `ignore`, not `flush`: this table isn't active, so the
                // TLB holds nothing for it.
                unsafe { mapper.map_to(page, frame, flags, frame_allocator).ok()?.ignore() };
            }
        }
    }

    write_user(mapper, physical_memory_offset, vaddr, file_bytes)
}
