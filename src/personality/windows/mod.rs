// ============================================================
// personality/windows/mod.rs
// Windows programs: 64-bit ones, text only, and so far only simple ones.
//
// A Windows program doesn't make system calls itself. It calls functions in
// DLLs, and the lowest of them, ntdll.dll, makes the calls. Their numbers
// change from one Windows to the next, so programs can't know them. That's
// where Velora comes in: ntdll.dll and kernel32.dll here are its own
// (disk/windows/), and only they know the numbers below.
//
//   program -> kernel32.dll -> ntdll.dll -> `syscall` -> this file
//
// To start a program, the kernel maps it and ntdll, makes the blocks where
// Windows programs find things (TEB, PEB and the parameters), and starts
// ntdll, which loads the other DLLs and then the program (see ntdll.c).
//
// The calls follow Windows' convention: the number in RAX, arguments in R10,
// RDX, R8, R9 and then on the stack, and an NTSTATUS back in EAX. Layouts
// are Microsoft's published ones or were learned from Wine and ReactOS. No
// code comes from either. windows.md says what's missing.
// ============================================================

pub mod pe;
mod status;

use super::Personality;
use crate::elf::{self, ElfFile, LoadedProgram, STACK_END, STACK_LIMIT, Source, StartInfo};
use crate::entry::SyscallFrame;
use crate::error::Error;
use crate::scheduler::{self, with_kernel_page_table};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use crate::{descriptor, file, memory, process};
use alloc::string::String;
use alloc::vec::Vec;
use x86_64::VirtAddr;
use x86_64::structures::paging::OffsetPageTable;

pub static PERSONALITY: Personality = Personality { name: "windows", recognizes, load, syscall, interrupt };

/// Where Velora's own Windows DLLs are.
const SYSTEM: &str = "/windows/system32";

// The calls, as disk/windows/ntdll.c has them. Windows' names, Velora's
// numbers.
const NT_TERMINATE_PROCESS: u32 = 0;
const NT_WRITE_FILE: u32 = 1;
const NT_PROTECT_VIRTUAL_MEMORY: u32 = 2;
/// Velora's own: find a DLL and map it. (On Windows that's three calls:
/// open the file, make a section of it, map that.)
const NT_VELORA_MAP_DLL: u32 = 3;

/// "MZ", as every Windows program begins. DOS ones do too: `pe::read` tells.
fn recognizes(header: &[u8]) -> bool {
    header.starts_with(b"MZ")
}

// ============================================================
// Starting a program
// ============================================================

const PAGE_SIZE: u64 = 4096;
/// The thread's block (TEB), which GS points at.
const TEB: u64 = 0x0000_7FFF_0000_0000;
const TEB_SIZE: u64 = 2 * PAGE_SIZE;
/// The process's block (PEB).
const PEB: u64 = TEB + 0x1_0000;
/// The parameters: command line, environment, standard handles.
const PARAMETERS: u64 = TEB + 0x2_0000;
/// Where the strings start in them, after RTL_USER_PROCESS_PARAMETERS.
const PARAMETERS_SIZE: u64 = 0x440;

/// A block of a program's memory while it's being written.
struct Block {
    address: u64,
    bytes: Vec<u8>,
}

impl Block {
    fn new(address: u64, size: u64) -> Block {
        Block { address, bytes: alloc::vec![0; size as usize] }
    }

    fn put(&mut self, at: usize, bytes: &[u8]) {
        self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn put_u64(&mut self, at: usize, value: u64) {
        self.put(at, &value.to_le_bytes());
    }

    /// Add `text` at the end, and point the UNICODE_STRING at `at` to it:
    /// its length in bytes, the room it has, and its address. The length is
    /// 16 bits, so TooManyArguments if it's longer.
    fn put_string(&mut self, at: usize, text: &[u16]) -> Result<(), Error> {
        let length = u16::try_from(text.len() * 2).ok().filter(|&length| length < 0xFFFE).ok_or(Error::TooManyArguments)?;
        let address = self.address + self.bytes.len() as u64;
        self.put(at, &length.to_le_bytes());
        self.put(at + 2, &(length + 2).to_le_bytes());
        self.put_u64(at + 8, address);
        self.append(text);
        self.append(&[0]);
        Ok(())
    }

    fn append(&mut self, text: &[u16]) {
        self.bytes.extend(text.iter().flat_map(|unit| unit.to_le_bytes()));
    }
}

/// A Unix string as UTF-16. What isn't UTF-8 becomes U+FFFD.
fn wide(bytes: &[u8]) -> Vec<u16> {
    String::from_utf8_lossy(bytes).encode_utf16().collect()
}

/// A path as a Windows program has it: C: is the whole disk.
fn windows_path(path: &[u8]) -> Vec<u16> {
    let drive: &[u8] = if path.starts_with(b"/") { b"C:" } else { b"" };
    let mut out = wide(drive);
    out.extend(wide(path).iter().map(|&unit| if unit == b'/' as u16 { b'\\' as u16 } else { unit }));
    out
}

/// One command line of `arguments`. Windows programs get a single string,
/// and their C library splits it again: words with spaces go in quotes, a
/// quote gets a backslash before it, and backslashes just before a quote
/// are doubled.
pub fn command_line(arguments: &[&[u8]]) -> Vec<u8> {
    let mut line = Vec::new();
    for (i, argument) in arguments.iter().enumerate() {
        if i > 0 {
            line.push(b' ');
        }
        if !argument.is_empty() && !argument.iter().any(|b| b" \t\n\x0B\"".contains(b)) {
            line.extend_from_slice(argument);
            continue;
        }
        line.push(b'"');
        let mut backslashes = 0;
        for &byte in *argument {
            if byte == b'"' {
                line.resize(line.len() + backslashes + 1, b'\\');
            }
            backslashes = if byte == b'\\' { backslashes + 1 } else { 0 };
            line.push(byte);
        }
        line.resize(line.len() + backslashes, b'\\');
        line.push(b'"');
    }
    line
}

/// Descriptors as Windows handles: multiples of 4, and never 0.
fn handle_of(fd: u64) -> u64 {
    fd * 4 + 4
}

/// The descriptor a handle is. (Windows ignores the lowest two bits too.)
fn descriptor_of(handle: u64) -> Option<u64> {
    (handle / 4).checked_sub(1)
}

fn thread_block() -> Block {
    let mut teb = Block::new(TEB, TEB_SIZE);
    teb.put_u64(0x08, STACK_END); // StackBase
    // StackLimit: how far down the stack is in use. All of it, as far as the
    // program needs to know: the kernel gives it pages wherever it's touched.
    teb.put_u64(0x10, STACK_END - STACK_LIMIT);
    teb.put_u64(0x30, TEB); // Self
    teb.put_u64(0x60, PEB); // ProcessEnvironmentBlock
    teb.put_u64(0x1478, STACK_END - STACK_LIMIT); // DeallocationStack
    teb
}

fn process_block(image_base: u64) -> Block {
    let mut peb = Block::new(PEB, PAGE_SIZE);
    peb.put_u64(0x10, image_base); // ImageBaseAddress
    peb.put_u64(0x20, PARAMETERS); // ProcessParameters
    peb.put(0xB8, &1u32.to_le_bytes()); // NumberOfProcessors
    // Which Windows this is like: 10.0, build 19045.
    peb.put(0x118, &10u32.to_le_bytes()); // OSMajorVersion
    peb.put(0x120, &19045u16.to_le_bytes()); // OSBuildNumber
    peb.put(0x124, &2u32.to_le_bytes()); // OSPlatformId: NT
    peb
}

fn parameters(start: &StartInfo) -> Result<Block, Error> {
    let mut block = Block::new(PARAMETERS, PARAMETERS_SIZE);
    block.put(0x08, &1u32.to_le_bytes()); // Flags: addresses, not offsets
    for (at, fd) in [(0x20, 0), (0x28, 1), (0x30, 2)] {
        block.put_u64(at, handle_of(fd)); // StandardInput, Output, Error
    }
    block.put_string(0x60, &windows_path(start.execfn))?; // ImagePathName
    block.put_string(0x70, &wide(&command_line(start.argv)))?; // CommandLine
    // The environment: each string with its NUL, and one more at the end.
    let environment = block.address + block.bytes.len() as u64;
    block.put_u64(0x80, environment);
    for variable in start.envp {
        block.append(&wide(variable));
        block.append(&[0]);
    }
    block.append(&[0, 0]);
    let size = block.bytes.len() as u32;
    block.put(0x00, &size.to_le_bytes()); // MaximumLength
    block.put(0x04, &size.to_le_bytes()); // Length
    block.put_u64(0x3F0, block.address + size as u64 - environment); // EnvironmentSize
    Ok(block)
}

/// Load the program in `file`: see the top of this file.
fn load(file: &ElfFile, _args: &[u8], start: &StartInfo) -> Result<(OffsetPageTable<'static>, LoadedProgram), Error> {
    let image = pe::read(file)?;
    if image.is_dll {
        return Err(Error::NotAProgram);
    }
    let path = alloc::format!("{SYSTEM}/ntdll.dll");
    let ntdll = file::open_inode(&path).inspect_err(|error| {
        crate::serial_println!("[windows] {}: {:?}", path, error);
    })?;
    let ntdll = ElfFile::new(Source::File(ntdll));
    let ntdll_image = pe::read(&ntdll)?;
    let blocks = [thread_block(), process_block(0), parameters(start)?];

    let offset = memory::physical_memory_offset();
    let allocator = &mut memory::GlobalFrameAllocator;
    let (table, mut mapper) = unsafe { memory::new_address_space(offset, allocator) };
    let loaded = (|| {
        // ntdll first, so it always has the place it was made for: nobody
        // is there to correct it if it doesn't.
        let ntdll = pe::map(&ntdll, &ntdll_image, table)?;
        let program = pe::map(file, &image, table)?;
        if ntdll.entry == 0 || program.entry == 0 {
            return Err(Error::NotAProgram);
        }
        for block in &blocks {
            elf::map_segment(&mut mapper, offset, allocator, &block.bytes, block.address, block.bytes.len() as u64, true, false)?;
        }
        elf::write_user(&mapper, offset, PEB + 0x10, &program.base.to_le_bytes()).ok_or(Error::NotAProgram)?;
        // The top page to begin with. It grows as it's touched.
        elf::map_segment(&mut mapper, offset, allocator, &[], STACK_END - PAGE_SIZE, PAGE_SIZE, true, false)?;
        Ok(ntdll.entry)
    })();
    match loaded {
        Ok(entry) => Ok((
            mapper,
            LoadedProgram {
                page_table: table,
                entry: VirtAddr::new(entry),
                // As if called: 8 past a multiple of 16, with the return
                // address (none: 0) there and the 32 bytes above it that
                // every function may use.
                stack_top: VirtAddr::new(STACK_END - 0x78),
                args_ptr: VirtAddr::zero(),
                args_len: 0,
                brk_start: 0,
                gs_base: TEB,
            },
        )),
        Err(error) => {
            unsafe { memory::free_address_space(table, offset, 0..0, allocator) };
            Err(error)
        }
    }
}

// ============================================================
// The calls
// ============================================================

fn syscall(frame: &mut SyscallFrame) -> u64 {
    let result = match frame.rax as u32 {
        NT_TERMINATE_PROCESS => terminate_process(frame.r10, frame.rdx as u32),
        NT_WRITE_FILE => write_file(frame),
        NT_PROTECT_VIRTUAL_MEMORY => protect_memory(frame),
        NT_VELORA_MAP_DLL => map_dll(frame.r10, frame.rdx),
        number => {
            crate::serial_println!("[windows] unknown call {}", number);
            Err(Error::NoSuchCall)
        }
    };
    let result = match result {
        Ok(()) => status::SUCCESS as u64,
        // Stopped (Ctrl+Z) and continued, or killed, which the program
        // doesn't get to see. If it goes on, the call is made again.
        Err(Error::InterruptedEarly) => (-Error::InterruptedEarly) as u64,
        Err(error) => status::of(error) as u64,
    };
    process::deliver_signals(frame, result)
}

/// No Windows program uses `int 0x80`.
fn interrupt(_number: u64, _arguments: [u64; 4]) -> u64 {
    status::INVALID_SYSTEM_SERVICE as u64
}

/// `N` bytes of the program's at `address`.
fn read<const N: usize>(address: u64) -> Result<[u8; N], Error> {
    if !user_range_ok(address, N, false) {
        return Err(Error::BadAddress);
    }
    let mut out = [0; N];
    copy_from_user(address, &mut out);
    Ok(out)
}

fn read_u64(address: u64) -> Result<u64, Error> {
    read(address).map(u64::from_le_bytes)
}

fn write(address: u64, bytes: &[u8]) -> Result<(), Error> {
    if !user_range_ok(address, bytes.len(), true) {
        return Err(Error::BadAddress);
    }
    copy_to_user(address, bytes);
    Ok(())
}

/// The call's argument number `index`, from 0, of those on the stack: the
/// fifth and up. Below them are the return address and 32 bytes for the
/// function called.
fn stack_argument(frame: &SyscallFrame, index: u64) -> Result<u64, Error> {
    read_u64(frame.user_rsp.wrapping_add(0x28 + index * 8))
}

/// Whether `handle` means the process itself (what GetCurrentProcess gives).
fn is_self(handle: u64) -> bool {
    handle == u64::MAX
}

/// NtTerminateProcess(process, status). A Unix parent sees the lowest 8 bits
/// of the status, so one that isn't 0 but would look like it becomes 1.
fn terminate_process(process: u64, status: u32) -> Result<(), Error> {
    // 0 is for ending the process's other threads. There are none yet.
    if process == 0 {
        return Ok(());
    }
    if !is_self(process) {
        return Err(Error::NotOpen);
    }
    process::exit(match status {
        0 => 0,
        status => (status as u64 & 0xFF).max(1),
    })
}

/// NtWriteFile(file, event, apc, apc_context, status_block, buffer, length,
/// offset, key): write at the file's own position, and wait until it's done.
fn write_file(frame: &SyscallFrame) -> Result<(), Error> {
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    let status_block = stack_argument(frame, 0)?;
    let buffer = stack_argument(frame, 1)?;
    let length = stack_argument(frame, 2)? as u32 as u64;
    let offset = stack_argument(frame, 3)?;
    if frame.rdx != 0 || frame.r8 != 0 || offset != 0 {
        return Err(Error::NotSupported); // to be told later, or a place in the file
    }
    if !user_range_ok(status_block, 16, true) {
        return Err(Error::BadAddress);
    }
    if !with_kernel_page_table(|| scheduler::fd_get(fd).is_some()) {
        return Err(Error::NotOpen);
    }

    let written = match crate::socket::write(fd, buffer, length) {
        Some(result) if result == -Error::InterruptedEarly => return Err(Error::InterruptedEarly),
        Some(result) => u64::try_from(result).map_err(|_| Error::NoReader)?,
        None => write_bytes(fd, buffer, length)?,
    };
    if written > 0 && crate::inotify::watched() {
        with_kernel_page_table(|| file::tell(fd, crate::inotify::IN_MODIFY));
    }
    // IO_STATUS_BLOCK: the status, and how much was written.
    let mut done = [0; 16];
    done[8..].copy_from_slice(&written.to_le_bytes());
    write(status_block, &done)
}

/// Write it all, or as much as there was before an error or a signal: then
/// kernel32 asks for the rest, and hears of the error if it's still there.
fn write_bytes(fd: u64, buffer: u64, length: u64) -> Result<u64, Error> {
    let mut written = 0;
    while written < length {
        let chunk = (length - written).min(4096) as usize;
        let mut staged = [0; 4096];
        let result = buffer.checked_add(written).filter(|&from| user_range_ok(from, chunk, false)).ok_or(Error::BadAddress).and_then(|from| {
            copy_from_user(from, &mut staged[..chunk]);
            descriptor::write(fd, &staged[..chunk], &mut || {})
        });
        match result {
            Ok(count) => written += count as u64,
            Err(_) if written > 0 => break,
            Err(error) => return Err(error),
        }
    }
    Ok(written)
}

/// Windows' protections, one of these at a time.
fn protection_of(value: u32) -> Option<memory::Protection> {
    let (access, write, execute) = match value {
        0x01 => (false, false, false),        // PAGE_NOACCESS
        0x02 => (true, false, false),         // PAGE_READONLY
        0x04 | 0x08 => (true, true, false),   // PAGE_READWRITE, PAGE_WRITECOPY
        0x10 | 0x20 => (true, false, true),   // PAGE_EXECUTE, PAGE_EXECUTE_READ
        0x40 | 0x80 => (true, true, true),    // PAGE_EXECUTE_READWRITE, _WRITECOPY
        _ => return None,
    };
    Some(memory::Protection { access, write, execute })
}

/// The same the other way round.
fn protection_value(protection: memory::Protection) -> u32 {
    match (protection.access, protection.write, protection.execute) {
        (false, ..) => 0x01,
        (_, false, false) => 0x02,
        (_, true, false) => 0x04,
        (_, false, true) => 0x20,
        (_, true, true) => 0x40,
    }
}

/// NtProtectVirtualMemory(process, &address, &size, protection, &old): for
/// the whole pages the range touches. Address and size come back as those
/// pages, and `old` is what the first one's protection was.
fn protect_memory(frame: &SyscallFrame) -> Result<(), Error> {
    if !is_self(frame.r10) {
        return Err(Error::NotOpen);
    }
    let old = stack_argument(frame, 0)?;
    let (address, size) = (read_u64(frame.rdx)?, read_u64(frame.r8)?);
    let protection = protection_of(frame.r9 as u32).ok_or(Error::InvalidArgument)?;
    let start = address & !(PAGE_SIZE - 1);
    let end = address.checked_add(size).and_then(|end| end.checked_add(PAGE_SIZE - 1)).ok_or(Error::InvalidArgument)? & !(PAGE_SIZE - 1);
    if size == 0 || end > elf::USER_LIMIT {
        return Err(Error::InvalidArgument);
    }
    for (pointer, length) in [(frame.rdx, 8), (frame.r8, 8), (old, 4)] {
        if !user_range_ok(pointer, length, true) {
            return Err(Error::BadAddress);
        }
    }
    let table = scheduler::current_page_table();
    let before = with_kernel_page_table(|| {
        let offset = memory::physical_memory_offset();
        let before = memory::protection_at(table, start, offset).ok_or(Error::InvalidArgument)?;
        memory::protect_user_pages(table, start, (end - start) / PAGE_SIZE, protection, false, offset)
            .map_err(|_| Error::InvalidArgument)?;
        Ok(before)
    })?;
    // `old` first: these may be in the pages just protected, which is the
    // program's own doing, and then it hears of it.
    write(old, &protection_value(before).to_le_bytes())?;
    write(frame.rdx, &start.to_le_bytes())?;
    write(frame.r8, &(end - start).to_le_bytes())
}

/// NtVeloraMapDll(&name, &base): map the DLL called `name` (a UNICODE_STRING,
/// with no directory) and say where. Velora's own come first; then whatever
/// is beside the program. File names are case-sensitive here and DLL names
/// aren't, so it's looked for as written and in lower case.
fn map_dll(name: u64, base: u64) -> Result<(), Error> {
    const LONGEST: usize = 255;
    let string: [u8; 16] = read(name)?;
    let length = u16::from_le_bytes([string[0], string[1]]) as usize;
    let buffer = u64::from_le_bytes(string[8..].try_into().unwrap());
    if length == 0 || length % 2 != 0 || length > LONGEST * 2 {
        return Err(Error::InvalidArgument);
    }
    let mut units = [0; LONGEST * 2];
    if !user_range_ok(buffer, length, false) || !user_range_ok(base, 8, true) {
        return Err(Error::BadAddress);
    }
    copy_from_user(buffer, &mut units[..length]);

    let table = scheduler::current_page_table();
    let mapped = with_kernel_page_table(|| {
        let units = units[..length].chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
        let name: String = char::decode_utf16(units).collect::<Result<_, _>>().map_err(|_| Error::InvalidArgument)?;
        if name.contains(['/', '\\', ':', '\0']) {
            return Err(Error::InvalidArgument);
        }
        let lower = name.to_ascii_lowercase();
        let program = scheduler::current_exe();
        let beside = program.rsplit_once('/').map_or("", |(directory, _)| directory);
        let places = [(SYSTEM, &lower), (beside, &name), (beside, &lower)];
        let mut found = Err(Error::NotFound);
        for (directory, name) in places {
            found = file::open_inode(&alloc::format!("{directory}/{name}"));
            if !matches!(found, Err(Error::NotFound)) {
                break;
            }
        }
        let dll = ElfFile::new(Source::File(found?));
        let image = pe::read(&dll)?;
        if !image.is_dll {
            return Err(Error::NotAProgram);
        }
        pe::map(&dll, &image, table)
    })?;
    write(base, &mapped.base.to_le_bytes())
}

#[test_case]
fn turns_handles_into_descriptors() {
    for fd in [0, 1, 2, 1000] {
        assert_eq!(descriptor_of(handle_of(fd)), Some(fd));
    }
    assert_eq!(descriptor_of(0), None);
    assert_eq!(descriptor_of(3), None);
}
