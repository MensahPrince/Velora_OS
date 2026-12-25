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
// zero-filled BSS (its pages past the file's data get a frame only when
// touched: `memory::ZERO_FILL`), two segments sharing a page, and the initial stack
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

use crate::error::Error;
use crate::memory;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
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
/// heap (which grows up from the program's end, see `LoadedProgram::brk_start`).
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
/// to the stack is left for its heap and `mmap` regions (src/personality/linux/mod.rs).
const PROGRAM_LIMIT: u64 = 0x0000_7F80_0000_0000;
/// One past the highest address a program can map anything at: the top of
/// the user half (the stack and argument page included).
pub const USER_LIMIT: u64 = 0x0000_7FFF_FFFF_F000;

/// Where a position-independent program (ET_DYN: static-PIE, or PIE with
/// an interpreter) is loaded, as Linux's 0x5555_5555_4000 without its
/// randomisation: well above the kernel heap, below the `mmap` region
/// (src/personality/linux/mod.rs), with room for its heap to grow between.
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
const AT_PLATFORM: u64 = 15;
const AT_HWCAP: u64 = 16;
const AT_CLKTCK: u64 = 17;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
const AT_HWCAP2: u64 = 26;
const AT_EXECFN: u64 = 31;


/// The size of an ELF64 program header, which `e_phentsize` must be.
const PHDR_SIZE: u16 = 56;
/// The most a PT_INTERP name can take, its NUL included (PATH_MAX).
const INTERP_MAX: u64 = 4096;

/// `?` for an `Option` in a function returning `Result<_, Error>`: a file
/// that doesn't hold together is NotAProgram.
trait OrNoexec<T> {
    fn or_noexec(self) -> Result<T, Error>;
}

impl<T> OrNoexec<T> for Option<T> {
    fn or_noexec(self) -> Result<T, Error> {
        self.ok_or(Error::NotAProgram)
    }
}
/// Where `args` (see `load`) ends up in the new address space: one more
/// page, right above the stack page. Always mapped, even for an empty
/// `args` — one page is far more than `syscall::sys_spawn`'s own cap on
/// how many argument bytes it'll ever copy in, so there's no real cost to
/// not special-casing the empty case.
const ARGS_SIZE: u64 = PAGE_SIZE;

/// Everything needed to actually run a loaded program, of any system's.
pub struct LoadedProgram {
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
    /// highest segment. `brk` (src/personality/linux/mod.rs) grows the heap up from here.
    pub brk_start: u64,
    /// The GS base its first thread starts with: where a Windows program
    /// finds its thread's block. 0 for the others.
    pub gs_base: u64,
    /// Which addresses are taken, for systems that keep account of it.
    pub regions: Option<crate::regions::Regions>,
}

/// Read a little-endian integer at `base + offset` — `None` if that range
/// falls outside `bytes` at all, computed via `checked_add` rather than
/// plain `+` so a `base`/`offset` combination near `usize::MAX` (fully
/// attacker-controlled: `base` is usually a program-header offset read
/// straight out of the file) fails cleanly instead of overflowing.
fn read_u16(elf: &ElfFile, base: usize, offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(elf.header_bytes(base.checked_add(offset)?, 2)?.try_into().ok()?))
}
fn read_u32(elf: &ElfFile, base: usize, offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(elf.header_bytes(base.checked_add(offset)?, 4)?.try_into().ok()?))
}
fn read_u64(elf: &ElfFile, base: usize, offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(elf.header_bytes(base.checked_add(offset)?, 8)?.try_into().ok()?))
}

/// Where an ELF file's bytes come from: memory (a program Velora built
/// itself, or read whole), or a file in the page cache.
pub enum Source<'a> {
    Bytes(&'a [u8]),
    File(Arc<crate::cache::Inode>),
}

/// An ELF file being loaded (or another system's program: then only `read`
/// and `header` mean anything). Its ELF header and program header table are
/// read once, into memory; everything else (the interpreter's name, each
/// segment's contents) is read from the file when needed, a page at a
/// time, straight into the new program's pages. A program never has to
/// fit in the kernel heap whole (Neovim is 8 MiB of a 16 MiB heap).
/// Anything here runs under the kernel's page table: the page cache's
/// bookkeeping is on its heap.
pub struct ElfFile<'a> {
    source: Source<'a>,
    size: u64,
    /// The file's first bytes, up to the ELF header's 64.
    header: Vec<u8>,
    /// The program header table, as far as it's in the file, and where
    /// in the file it starts.
    phdrs: Vec<u8>,
    phoff: usize,
}

impl<'a> ElfFile<'a> {
    pub fn new(source: Source<'a>) -> ElfFile<'a> {
        let size = match &source {
            Source::Bytes(bytes) => bytes.len() as u64,
            Source::File(inode) => inode.size(),
        };
        let mut elf = ElfFile { source, size, header: Vec::new(), phdrs: Vec::new(), phoff: 0 };
        elf.header = elf.read_vec(0, size.min(64) as usize).unwrap_or_default();
        // The table's place and size from the header, if it has them;
        // `elf_type` checks they're sensible, so only a 64 KiB table at
        // most is read here.
        let (Some(phoff), Some(phentsize), Some(phnum)) =
            (read_u64(&elf, 0, 32), read_u16(&elf, 0, 54), read_u16(&elf, 0, 56))
        else {
            return elf;
        };
        let length = (phentsize as u64 * phnum as u64).min(65536);
        if phoff < size {
            let end = phoff.saturating_add(length).min(size);
            elf.phoff = phoff as usize;
            elf.phdrs = elf.read_vec(phoff, (end - phoff) as usize).unwrap_or_default();
        }
        elf
    }

    /// `len` bytes at `offset` from the header or the program header
    /// table: None if they're not all in one of them (or past the end of
    /// the file).
    fn header_bytes(&self, offset: usize, len: usize) -> Option<&[u8]> {
        let end = offset.checked_add(len)?;
        if end <= self.header.len() {
            return Some(&self.header[offset..end]);
        }
        let within = offset.checked_sub(self.phoff)?;
        self.phdrs.get(within..within.checked_add(len)?)
    }

    /// Fill `out` from the file at `offset`: None if that runs past its
    /// end (or the disk fails).
    pub(crate) fn read(&self, offset: u64, out: &mut [u8]) -> Option<()> {
        let end = offset.checked_add(out.len() as u64)?;
        if end > self.size {
            return None;
        }
        match &self.source {
            Source::Bytes(bytes) => out.copy_from_slice(&bytes[offset as usize..end as usize]),
            Source::File(inode) => {
                if inode.read(offset, out).ok()? != out.len() {
                    return None;
                }
            }
        }
        Some(())
    }

    pub(crate) fn read_vec(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
        let mut out = alloc::vec![0u8; len];
        self.read(offset, &mut out)?;
        Some(out)
    }

    /// The file, for mapping its pages without reading them. None if it's
    /// only in memory.
    fn hold(&self) -> Option<crate::mapped::Held> {
        match &self.source {
            Source::Bytes(_) => None,
            Source::File(inode) => crate::mapped::hold(inode),
        }
    }

    /// How long the file is.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The file's first 64 bytes, or fewer if it's shorter.
    pub fn header(&self) -> &[u8] {
        &self.header
    }

    /// Whether the file starts with `prefix` (`#!`, for a script).
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        self.header.starts_with(prefix)
    }

    /// The file's first `len` bytes, or all of it if it's shorter.
    pub fn first_bytes(&self, len: usize) -> Vec<u8> {
        self.read_vec(0, (self.size as usize).min(len)).unwrap_or_default()
    }
}

/// `path` becomes `argv[0]`; `args` is split on spaces into the rest of
/// argv, and is also copied in verbatim for Velora's own programs, which
/// take it in RDI/RSI (see `LoadedProgram::args_ptr`).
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
/// `user_copy::copy_from_user`) — this loader needed the same treatment.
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
    /// The path it was run by, for AT_EXECFN.
    pub execfn: &'a [u8],
    /// Who it runs as.
    pub credentials: crate::cred::Credentials,
}

/// The ELF type (ET_EXEC or ET_DYN) of an x86-64 ELF64 file this loader
/// accepts; NotAProgram otherwise. As Linux's `load_elf_binary`, the program
/// headers must be ELF64's size (`e_phentsize` 56), and there must be at
/// least one and at most 64 KiB of them.
fn elf_type(elf: &ElfFile) -> Result<u16, Error> {
    let header = &elf.header;
    if header.len() < 64 || header[0..4] != EI_MAG || header[4] != ELFCLASS64 || header[5] != ELFDATA2LSB {
        return Err(Error::NotAProgram);
    }
    let kind = read_u16(elf, 0, 16).or_noexec()?;
    if (kind != ET_EXEC && kind != ET_DYN) || read_u16(elf, 0, 18).or_noexec()? != EM_X86_64 {
        return Err(Error::NotAProgram);
    }
    let phentsize = read_u16(elf, 0, 54).or_noexec()?;
    let phnum = read_u16(elf, 0, 56).or_noexec()? as u64;
    if phentsize != PHDR_SIZE || phnum == 0 || phnum * PHDR_SIZE as u64 > 65536 {
        return Err(Error::NotAProgram);
    }
    Ok(kind)
}

/// The interpreter a dynamically linked program names (its first
/// PT_INTERP segment, e.g. `/lib/ld-musl-x86_64.so.1`), for the caller to
/// read and hand to `load`; `None` for a static program. As Linux's
/// `load_elf_binary`: NotAProgram if the name takes fewer than 2 or more than
/// PATH_MAX bytes or doesn't end in a NUL, DeviceFailed if it's past the end of
/// the file. A name that isn't UTF-8, or is empty, can't name a file
/// (NotFound).
pub fn interpreter_path(elf: &ElfFile) -> Result<Option<String>, Error> {
    elf_type(elf)?;
    let phoff = read_u64(elf, 0, 32).or_noexec()? as usize;
    let phnum = read_u16(elf, 0, 56).or_noexec()? as usize;
    for i in 0..phnum {
        let ph = phoff.checked_add(i * PHDR_SIZE as usize).or_noexec()?;
        if read_u32(elf, ph, 0).ok_or(Error::DeviceFailed)? != PT_INTERP {
            continue;
        }
        let offset = read_u64(elf, ph, 8).ok_or(Error::DeviceFailed)?;
        let size = read_u64(elf, ph, 32).ok_or(Error::DeviceFailed)?;
        if !(2..=INTERP_MAX).contains(&size) {
            return Err(Error::NotAProgram);
        }
        let name = elf.read_vec(offset, size as usize).ok_or(Error::DeviceFailed)?;
        if name[name.len() - 1] != 0 {
            return Err(Error::NotAProgram);
        }
        let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
        let name = core::str::from_utf8(name).map_err(|_| Error::NotFound)?;
        return if name.is_empty() { Err(Error::NotFound) } else { Ok(Some(String::from(name))) };
    }
    Ok(None)
}

pub fn load(
    elf: &ElfFile,
    interpreter: Option<&ElfFile>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut (impl FrameAllocator<Size4KiB> + FrameDeallocator<Size4KiB>),
    args: &[u8],
    start: &StartInfo,
) -> Result<(OffsetPageTable<'static>, LoadedProgram), Error> {
    elf_type(elf)?;
    // An interpreter is a shared object (musl's is its libc.so), loaded at
    // its own base. A PT_INTERP of its own is ignored, as Linux ignores it.
    if let Some(interpreter) = interpreter {
        if elf_type(interpreter)? != ET_DYN {
            return Err(Error::NotAProgram);
        }
    }

    let (l4_frame, mut mapper) =
        unsafe { memory::new_address_space(physical_memory_offset, frame_allocator) };

    match load_segments_and_stack(elf, interpreter, l4_frame, &mut mapper, physical_memory_offset, frame_allocator, args, start) {
        Ok((entry, stack_top, args_ptr, args_len, brk_start)) => Ok((
            mapper,
            LoadedProgram {
                page_table: l4_frame,
                entry,
                stack_top,
                args_ptr,
                args_len,
                brk_start,
                gs_base: 0,
                regions: None,
            },
        )),
        Err(errno) => {
            unsafe { memory::free_address_space(l4_frame, physical_memory_offset, 0..0, frame_allocator) };
            Err(errno)
        }
    }
}

/// The part of `load` that can fail partway through, once the fixed ELF
/// header is already validated and `new_address_space` has already built
/// a fresh (so far empty) address space for it — pulled out on its own so
/// `load` can free that address space on failure (`mapper` may already
/// have some segments mapped into it from earlier iterations) instead of
/// leaking it.
#[allow(clippy::too_many_arguments)]
fn load_segments_and_stack(
    elf: &ElfFile,
    interpreter: Option<&ElfFile>,
    l4_frame: PhysFrame,
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    args: &[u8],
    start: &StartInfo,
) -> Result<(VirtAddr, VirtAddr, VirtAddr, u64, u64), Error> {
    // A position-independent program goes at PIE_BASE; a fixed-address
    // one where it says. Either must end below the interpreter, if any.
    let base = if elf_type(elf)? == ET_DYN { PIE_BASE } else { 0 };
    let limit = if interpreter.is_some() { INTERPRETER_BASE } else { PROGRAM_LIMIT };
    let program = map_image(elf, base, limit, l4_frame, mapper, physical_memory_offset, frame_allocator)?;
    let (entry, interpreter_base) = match interpreter {
        Some(interpreter) => {
            let image = map_image(
                interpreter,
                INTERPRETER_BASE,
                INTERPRETER_BASE + INTERPRETER_SPAN,
                l4_frame,
                mapper,
                physical_memory_offset,
                frame_allocator,
            )?;
            (image.entry, INTERPRETER_BASE)
        }
        None => (program.entry, 0),
    };
    // It can't be written to while it runs.
    if let Some(file) = elf.hold()
        && !memory::map_program(l4_frame, physical_memory_offset, &file)
    {
        return Err(Error::OutOfMemory);
    }
    let phdr_vaddr = program.phdr;
    let phentsize = program.phentsize;
    let phnum = program.phnum;
    let executable_stack = program.executable_stack;
    // The heap follows the program itself, not its interpreter.
    let brk_start = align_up(program.highest, PAGE_SIZE).or_noexec()?;

    let stack_end = STACK_END;
    let entry = VirtAddr::try_new(entry).ok().or_noexec()?;

    // Right above the stack, not sharing it: Velora's own programs read
    // their argument bytes from here (RDI/RSI at entry). Not writable:
    // nothing needs to mutate them.
    let args_bottom = stack_end;
    map_segment(mapper, physical_memory_offset, frame_allocator, args, args_bottom, ARGS_SIZE, false, false)?;
    let args_ptr = VirtAddr::try_new(args_bottom).ok().or_noexec()?;

    let auxv = [
        (AT_HWCAP, hardware_capabilities()),
        (AT_PAGESZ, PAGE_SIZE),
        // Clock ticks a second, for `times` and `sysconf(_SC_CLK_TCK)`:
        // Linux's USER_HZ.
        (AT_CLKTCK, 100),
        (AT_PHDR, phdr_vaddr),
        (AT_PHENT, phentsize as u64),
        (AT_PHNUM, phnum as u64),
        // The program's own entry: the interpreter jumps there once it's
        // done. Static programs start there directly.
        (AT_ENTRY, program.entry),
        (AT_BASE, interpreter_base),
        (AT_FLAGS, 0),
        (AT_UID, start.credentials.user.real as u64),
        (AT_EUID, start.credentials.user.effective as u64),
        (AT_GID, start.credentials.group.real as u64),
        (AT_EGID, start.credentials.group.effective as u64),
        (AT_SECURE, start.credentials.gained() as u64),
        // x86's second word of capabilities: ring-3 MWAIT and FSGSBASE,
        // neither of which Velora turns on.
        (AT_HWCAP2, 0),
    ];
    let stack_top = build_initial_stack(
        mapper,
        physical_memory_offset,
        frame_allocator,
        stack_end,
        executable_stack,
        start,
        &auxv,
    )?;

    Ok((entry, stack_top, args_ptr, args.len() as u64, brk_start))
}

/// AT_HWCAP on x86-64, as Linux gives it: the feature bits CPUID leaf 1
/// reports in EDX.
fn hardware_capabilities() -> u64 {
    core::arch::x86_64::__cpuid(1).edx as u64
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

/// Map every PT_LOAD segment of `elf` at `base` plus its p_vaddr: a
/// program (`base` 0 for ET_EXEC) or an interpreter. Everything has to end
/// at or below `limit`.
fn map_image(
    elf: &ElfFile,
    base: u64,
    limit: u64,
    l4_frame: PhysFrame,
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<Image, Error> {
    let entry = base.checked_add(read_u64(elf, 0, 24).or_noexec()?).or_noexec()?;
    let phoff = read_u64(elf, 0, 32).or_noexec()?;
    let phentsize = read_u16(elf, 0, 54).or_noexec()? as usize;
    let phnum = read_u16(elf, 0, 56).or_noexec()? as usize;
    // BSS pages past each segment's file data, given ZERO_FILL markers
    // once every segment is mapped (a later segment may start in one).
    let mut zero_fill: alloc::vec::Vec<(u64, u64, bool, bool)> = alloc::vec::Vec::new();
    // The file, if its pages can be read later.
    let later = elf.hold();

    let mut highest = 0u64;
    // Where the program headers themselves end up in memory, for AT_PHDR:
    // from PT_PHDR if there is one, otherwise worked out from whichever
    // PT_LOAD segment's file range covers them.
    let mut phdr = None;
    let mut executable_stack = true; // until a PT_GNU_STACK says otherwise

    for i in 0..phnum {
        let ph = (phoff as usize).checked_add(i.checked_mul(phentsize).or_noexec()?).or_noexec()?;
        let p_type = read_u32(elf, ph, 0).or_noexec()?;
        let p_offset = read_u64(elf, ph, 8).or_noexec()?;
        let p_vaddr = read_u64(elf, ph, 16).or_noexec()?;
        if p_type == PT_PHDR {
            phdr = Some(base.checked_add(p_vaddr).or_noexec()?);
        }
        if p_type == PT_GNU_STACK {
            executable_stack = read_u32(elf, ph, 4).or_noexec()? & PF_X != 0;
        }
        if p_type != PT_LOAD {
            continue;
        }
        let p_flags = read_u32(elf, ph, 4).or_noexec()?;
        let p_filesz = read_u64(elf, ph, 32).or_noexec()?;
        let p_memsz = read_u64(elf, ph, 40).or_noexec()?;
        if p_filesz > p_memsz {
            return Err(Error::NotAProgram);
        }
        let vaddr = base.checked_add(p_vaddr).or_noexec()?;
        let end = vaddr.checked_add(p_memsz).or_noexec()?;
        if vaddr < base || end > limit {
            return Err(Error::NotAProgram);
        }
        // More zeros than there is memory: Linux's overcommit check
        // refuses an allocation bigger than all of RAM.
        if p_memsz - p_filesz > memory::memory_stats().0 {
            return Err(Error::OutOfMemory);
        }

        let writable = p_flags & PF_W != 0;
        let executable = p_flags & PF_X != 0;
        // The segment's file bytes must all be in the file.
        if p_offset.checked_add(p_filesz).is_none_or(|file_end| file_end > elf.size) {
            return Err(Error::NotAProgram);
        }
        // The pages wholly of the file's bytes are read when they're touched
        // (`from`..`to`). The others that some of its bytes are in get their
        // frames now, with zeros around those; the pages after them, when
        // they're touched.
        let eager_end = if p_filesz == 0 { vaddr & !(PAGE_SIZE - 1) } else { align_up(vaddr + p_filesz, PAGE_SIZE).or_noexec()? };
        let eager_size = eager_end.saturating_sub(vaddr).min(p_memsz);
        let file_end = vaddr + p_filesz;
        let (from, to) = match &later {
            Some(_) if p_offset % PAGE_SIZE == vaddr % PAGE_SIZE && !shares_pages(elf, i, phoff as usize, phentsize, phnum) => {
                (align_up(vaddr, PAGE_SIZE).or_noexec()?, file_end & !(PAGE_SIZE - 1))
            }
            _ => (0, 0),
        };
        if let Some(file) = &later
            && from < to
        {
            for page in (from..to).step_by(PAGE_SIZE as usize) {
                if memory::kernel_uses_region(page, physical_memory_offset) {
                    return Err(Error::NotAProgram);
                }
                let index = (p_offset + (page - vaddr)) / PAGE_SIZE;
                if !memory::map_file_page(l4_frame, page, physical_memory_offset, file, index, memory::private_file(writable, executable)) {
                    return Err(Error::OutOfMemory);
                }
            }
            for (start, end) in [(vaddr, from), (to, file_end)] {
                map_segment(mapper, physical_memory_offset, frame_allocator, &[], start, end - start, writable, executable)?;
                copy_segment(elf, p_offset + (start - vaddr), end - start, start, mapper, physical_memory_offset)?;
            }
        } else {
            map_segment(mapper, physical_memory_offset, frame_allocator, &[], vaddr, eager_size, writable, executable)?;
            copy_segment(elf, p_offset, p_filesz, vaddr, mapper, physical_memory_offset)?;
        }
        let lazy_start = eager_end.max(vaddr & !(PAGE_SIZE - 1));
        let lazy_end = align_up(end, PAGE_SIZE).or_noexec()?;
        if lazy_start < lazy_end {
            zero_fill.push((lazy_start, lazy_end, writable, executable));
        }

        if phdr.is_none() && p_offset <= phoff && phoff < p_offset + p_filesz {
            phdr = Some(vaddr + (phoff - p_offset));
        }
        highest = highest.max(end);
    }
    if highest == 0 {
        return Err(Error::NotAProgram); // nothing to run
    }
    for (start, end, writable, executable) in zero_fill {
        for page in (start..end).step_by(PAGE_SIZE as usize) {
            zero_fill_page(l4_frame, mapper, physical_memory_offset, page, writable, executable)?;
        }
    }
    Ok(Image {
        entry,
        phdr: phdr.unwrap_or(0),
        phentsize: phentsize as u64,
        phnum: phnum as u64,
        highest,
        executable_stack,
    })
}

/// Whether segment `i` has a page that another of the segments has too. Both
/// put something there, so it can't be just a page of the file.
fn shares_pages(elf: &ElfFile, i: usize, phoff: usize, phentsize: usize, phnum: usize) -> bool {
    let pages = |i: usize| {
        let ph = phoff + i * phentsize;
        if read_u32(elf, ph, 0)? != PT_LOAD {
            return None;
        }
        let (start, size) = (read_u64(elf, ph, 16)?, read_u64(elf, ph, 40)?);
        Some((start / PAGE_SIZE, start.saturating_add(size).div_ceil(PAGE_SIZE))).filter(|_| size != 0)
    };
    let Some((start, end)) = pages(i) else { return false };
    (0..phnum).filter(|&other| other != i).filter_map(pages).any(|(from, to)| start < to && from < end)
}

/// A BSS page of a segment past its file data: a `ZERO_FILL` marker if
/// nothing is there. Another segment may already have mapped it (one that
/// starts in it): then that page just gets this segment's permissions
/// too, as `map_segment` does for a shared page. A marker already there
/// (another segment's BSS) is left as it is, gaining them likewise.
pub(crate) fn zero_fill_page(
    l4_frame: PhysFrame,
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    page_addr: u64,
    writable: bool,
    executable: bool,
) -> Result<(), Error> {
    use x86_64::structures::paging::mapper::TranslateResult;
    if memory::kernel_uses_region(page_addr, physical_memory_offset) {
        return Err(Error::NotAProgram);
    }
    let virt = VirtAddr::try_new(page_addr).ok().or_noexec()?;
    let page = Page::<Size4KiB>::containing_address(virt);
    match mapper.translate(virt) {
        TranslateResult::Mapped { flags: old, .. } => {
            let mut new = old;
            if writable {
                new |= PageTableFlags::WRITABLE;
            }
            if executable {
                new -= PageTableFlags::NO_EXECUTE;
            }
            if new != old {
                unsafe { mapper.update_flags(page, new).map_err(|_| Error::NotAProgram)?.ignore() };
            }
            Ok(())
        }
        TranslateResult::NotMapped => {
            if memory::map_zero_fill(l4_frame, page_addr, physical_memory_offset, writable, executable) {
                Ok(())
            } else {
                Err(Error::OutOfMemory)
            }
        }
        TranslateResult::InvalidFrameAddress(_) => Err(Error::NotAProgram),
    }
}

/// Lay out the initial process stack the way the Linux x86-64 ABI (and so
/// every C library's `_start`) expects, ending just below `stack_end`, map
/// as much of the stack as that takes (STACK_INITIAL at least, as Linux's
/// `setup_arg_pages`), and return the initial RSP. From that address
/// upward:
///
/// ```text
///   argc
///   argv[0] .. argv[argc-1], NULL
///   envp[0] .. envp[envc-1], NULL
///   auxv pairs ..., AT_RANDOM, AT_EXECFN, AT_PLATFORM, AT_NULL
///   ... padding ...
///   the argv and envp strings, the path it was run by (AT_EXECFN),
///   "x86_64" (AT_PLATFORM) and AT_RANDOM's 16 bytes
/// ```
///
/// RSP is 16-byte aligned, as the ABI requires at process entry. TooManyArguments if
/// it all takes more than half the stack limit (`execve` holds what it's
/// given to a quarter first).
fn build_initial_stack(
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    stack_end: u64,
    executable_stack: bool,
    start: &StartInfo,
    auxv: &[(u64, u64)],
) -> Result<VirtAddr, Error> {
    use alloc::vec::Vec;

    // Strings first, at the very top: the arguments, the environment,
    // then the ones the auxiliary vector points at.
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
    let execfn_offset = strings.len();
    strings.extend_from_slice(start.execfn);
    strings.push(0);
    let platform_offset = strings.len();
    strings.extend_from_slice(b"x86_64\0");
    let random_offset = strings.len();
    strings.extend_from_slice(&random_bytes());

    let words = 1 + arg_offsets.len() + 1 + env_offsets.len() + 1 + 2 * (auxv.len() + 4);
    let needed = strings.len() as u64 + words as u64 * 8 + 32;
    // `execve` holds the strings and their pointers to a quarter of the
    // stack limit; the rest of this is small, so half is plenty.
    if needed > STACK_LIMIT / 2 {
        return Err(Error::TooManyArguments);
    }
    let size = align_up(needed, PAGE_SIZE).or_noexec()?.max(STACK_INITIAL);
    map_segment(mapper, physical_memory_offset, frame_allocator, &[], stack_end - size, size, true, executable_stack)?;

    let strings_start = (stack_end - strings.len() as u64) & !15;
    let mut vector: Vec<u64> = Vec::with_capacity(words);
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
    for (key, offset) in [(AT_RANDOM, random_offset), (AT_EXECFN, execfn_offset), (AT_PLATFORM, platform_offset)] {
        vector.push(key);
        vector.push(strings_start + offset as u64);
    }
    vector.push(AT_NULL);
    vector.push(0);

    let vector_bytes: Vec<u8> = vector.iter().flat_map(|word| word.to_le_bytes()).collect();
    let rsp = (strings_start - vector_bytes.len() as u64) & !15;
    write_user(mapper, physical_memory_offset, strings_start, &strings).or_noexec()?;
    write_user(mapper, physical_memory_offset, rsp, &vector_bytes).or_noexec()?;
    VirtAddr::try_new(rsp).ok().or_noexec()
}

/// 16 bytes for AT_RANDOM, which C libraries use to seed stack-protector
/// canaries and pointer mangling: from the kernel's generator
/// (src/random.rs), as on Linux.
fn random_bytes() -> [u8; 16] {
    let mut out = [0u8; 16];
    crate::random::fill(&mut out);
    out
}

/// Copy `data` into the (not yet active) address space behind `mapper`,
/// starting at user virtual address `vaddr`, through the physical-memory-
/// offset alias. Every page touched must already be mapped.
pub(crate) fn write_user(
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

/// Copy `len` bytes of `elf` from `offset` into the (already mapped) pages
/// at `vaddr` of the address space behind `mapper`, a page at a time.
pub(crate) fn copy_segment(
    elf: &ElfFile,
    offset: u64,
    len: u64,
    vaddr: u64,
    mapper: &OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
) -> Result<(), Error> {
    let mut chunk = alloc::vec![0u8; PAGE_SIZE as usize];
    let mut done = 0;
    while done < len {
        // Up to the next page boundary of the destination.
        let at = vaddr + done;
        let count = (len - done).min(PAGE_SIZE - at % PAGE_SIZE) as usize;
        elf.read(offset + done, &mut chunk[..count]).or_noexec()?;
        write_user(mapper, physical_memory_offset, at, &chunk[..count]).or_noexec()?;
        done += count as u64;
    }
    Ok(())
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
/// NotAProgram — not a panic — if the range overflows, reaches the
/// non-canonical hole (bit 47 must be clear), or touches a 2 MiB region
/// the kernel itself uses (`memory::kernel_uses_region`: mapping there
/// would write into page tables every address space shares); OutOfMemory if
/// memory runs out.
pub(crate) fn map_segment(
    mapper: &mut OffsetPageTable<'_>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    file_bytes: &[u8],
    vaddr: u64,
    mem_size: u64,
    writable: bool,
    executable: bool,
) -> Result<(), Error> {
    if mem_size == 0 {
        return Ok(());
    }
    let last_byte = vaddr.checked_add(mem_size).and_then(|end| end.checked_sub(1)).or_noexec()?;
    if last_byte >= 0x0000_8000_0000_0000 {
        return Err(Error::NotAProgram);
    }

    let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if !file_bytes.is_empty() {
        flags |= memory::PRIVATE_FILE; // from the program's file, not zeros
    }
    if writable {
        flags |= PageTableFlags::WRITABLE;
    }
    if !executable {
        flags |= memory::no_execute();
    }

    let start_page = Page::<Size4KiB>::containing_address(VirtAddr::try_new(vaddr).ok().or_noexec()?);
    let end_page = Page::<Size4KiB>::containing_address(VirtAddr::try_new(last_byte).ok().or_noexec()?);

    for page in Page::range_inclusive(start_page, end_page) {
        let page_addr = page.start_address().as_u64();
        if memory::kernel_uses_region(page_addr, physical_memory_offset) {
            return Err(Error::NotAProgram);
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
                        unsafe { mapper.update_flags(page, new).map_err(|_| Error::NotAProgram)?.ignore() };
                    }
                }
            }
            Err(_) => {
                let frame = frame_allocator.allocate_frame().ok_or(Error::OutOfMemory)?;
                // Zeroed through the physical-offset alias, not through
                // `page`'s own address: this table isn't the active one yet.
                let dst = (physical_memory_offset + frame.start_address().as_u64()).as_mut_ptr::<u8>();
                unsafe { core::ptr::write_bytes(dst, 0, PAGE_SIZE as usize) };
                // `ignore`, not `flush`: this table isn't active, so the
                // TLB holds nothing for it.
                // The tables above it allow everything, whatever this page
                // does: else a region that starts with only read-only
                // pages could never have one made writable.
                let mapped = unsafe { mapper.map_to_with_table_flags(page, frame, flags, memory::user_table_flags(), frame_allocator) };
                mapped.map_err(|_| Error::OutOfMemory)?.ignore();
            }
        }
    }

    write_user(mapper, physical_memory_offset, vaddr, file_bytes).or_noexec()
}
