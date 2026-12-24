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
// ntdll, which loads the other DLLs and then the program (see its loader.rs).
//
// The calls follow Windows' convention: the number in RAX, arguments in R10,
// RDX, R8, R9 and then on the stack, and an NTSTATUS back in EAX. Layouts
// are Microsoft's published ones or were learned from Wine and ReactOS. No
// code comes from either. windows.md says what's missing.
// ============================================================

mod console;
mod files;
pub mod pe;
mod status;
mod threads;
mod virtual_memory;

pub use files::velora_path;

use super::Personality;
use crate::elf::{self, ElfFile, LoadedProgram, STACK_END, STACK_LIMIT, Source, StartInfo};
use crate::entry::SyscallFrame;
use crate::error::Error;
use crate::regions::{Region, Regions};
use crate::scheduler::{self, with_kernel_page_table};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use crate::waitable::Kind;
use crate::{descriptor, file, memory, process};
use alloc::string::String;
use alloc::vec::Vec;
use x86_64::VirtAddr;
use x86_64::structures::paging::OffsetPageTable;

pub static PERSONALITY: Personality = Personality { name: "windows", recognizes, load, syscall, interrupt };

/// Where Velora's own Windows DLLs are.
const SYSTEM: &str = "/windows/system32";

// The calls, as ntdll's calls.rs has them. Windows' names, Velora's
// numbers.
const NT_TERMINATE_PROCESS: u32 = 0;
const NT_WRITE_FILE: u32 = 1;
const NT_PROTECT_VIRTUAL_MEMORY: u32 = 2;
/// Velora's own: find a DLL and map it. (On Windows that's three calls:
/// open the file, make a section of it, map that.)
const NT_VELORA_MAP_DLL: u32 = 3;
const NT_ALLOCATE_VIRTUAL_MEMORY: u32 = 4;
const NT_FREE_VIRTUAL_MEMORY: u32 = 5;
const NT_QUERY_VIRTUAL_MEMORY: u32 = 6;
const NT_READ_FILE: u32 = 7;
const NT_QUERY_VOLUME_INFORMATION_FILE: u32 = 8;
/// Velora's own: the console's settings. (On Windows that's a request to the
/// console's driver.)
const NT_VELORA_CONSOLE: u32 = 9;
const NT_DELAY_EXECUTION: u32 = 10;
const NT_CREATE_FILE: u32 = 11;
const NT_CLOSE: u32 = 12;
const NT_QUERY_INFORMATION_FILE: u32 = 13;
const NT_SET_INFORMATION_FILE: u32 = 14;
const NT_QUERY_DIRECTORY_FILE: u32 = 15;
const NT_FLUSH_BUFFERS_FILE: u32 = 16;
const NT_QUERY_FULL_ATTRIBUTES_FILE: u32 = 17;
/// Velora's own: delete or rename a file, or make a directory the current one.
const NT_VELORA_NAME: u32 = 18;
const NT_QUERY_SYSTEM_TIME: u32 = 19;
const NT_DUPLICATE_OBJECT: u32 = 20;
const NT_CREATE_EVENT: u32 = 21;
const NT_SET_EVENT: u32 = 22;
const NT_RESET_EVENT: u32 = 23;
const NT_PULSE_EVENT: u32 = 24;
const NT_CREATE_MUTANT: u32 = 25;
const NT_RELEASE_MUTANT: u32 = 26;
const NT_CREATE_SEMAPHORE: u32 = 27;
const NT_RELEASE_SEMAPHORE: u32 = 28;
const NT_OPEN_EVENT: u32 = 29;
const NT_OPEN_MUTANT: u32 = 30;
const NT_OPEN_SEMAPHORE: u32 = 31;
const NT_WAIT_FOR_SINGLE_OBJECT: u32 = 32;
const NT_WAIT_FOR_MULTIPLE_OBJECTS: u32 = 33;
/// Velora's own: NtCreateThreadEx, but for where in ntdll a thread starts,
/// which ntdll says itself.
const NT_VELORA_CREATE_THREAD: u32 = 34;
const NT_TERMINATE_THREAD: u32 = 35;
const NT_SUSPEND_THREAD: u32 = 36;
const NT_RESUME_THREAD: u32 = 37;
const NT_QUERY_INFORMATION_THREAD: u32 = 38;
const NT_SET_INFORMATION_THREAD: u32 = 39;
const NT_OPEN_THREAD: u32 = 40;
const NT_YIELD_EXECUTION: u32 = 41;
/// It has no status: it answers with the number.
const NT_GET_CURRENT_PROCESSOR_NUMBER: u32 = 42;
/// Velora's own, for ntdll's locks: wait until somebody says that what's at an
/// address has changed, and say so.
const NT_VELORA_WAIT_ON_ADDRESS: u32 = 43;
const NT_VELORA_WAKE: u32 = 44;
const NT_QUERY_PERFORMANCE_COUNTER: u32 = 45;
const NT_QUERY_OBJECT: u32 = 46;
const NT_SET_INFORMATION_OBJECT: u32 = 47;
const NT_QUERY_INFORMATION_PROCESS: u32 = 48;
const NT_SET_INFORMATION_PROCESS: u32 = 49;

/// From the start of 1601, where Windows counts time from, to that of 1970,
/// in seconds.
const TO_1970: u64 = 11_644_473_600;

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

/// The first thread's.
fn thread_block() -> Block {
    let mut teb = Block::new(TEB, TEB_SIZE);
    let low = STACK_END - STACK_LIMIT;
    for (at, value) in threads::block_fields(TEB, low, low, STACK_END, 0) {
        teb.put_u64(at as usize, value);
    }
    teb
}

fn process_block(image_base: u64) -> Block {
    let mut peb = Block::new(PEB, PAGE_SIZE);
    peb.put_u64(0x10, image_base); // ImageBaseAddress
    peb.put_u64(0x20, PARAMETERS); // ProcessParameters
    peb.put(0xB8, &crate::this_core::used().count_ones().to_le_bytes()); // NumberOfProcessors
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
    block.put_string(0x38, &files::current_directory())?; // CurrentDirectory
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

/// Memory the kernel made for the program: PAGE_READWRITE.
fn add_private(regions: &mut Regions, start: u64, end: u64) {
    regions.add(Region { start, end, image: false, protection: 0x04, thread: 0 });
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
    let mut regions = Regions::new();
    let loaded = (|| {
        // ntdll first, so it always has the place it was made for: nobody
        // is there to correct it if it doesn't.
        let ntdll = pe::map(&ntdll, &ntdll_image, table, &mut regions)?;
        let program = pe::map(file, &image, table, &mut regions)?;
        if ntdll.entry == 0 || program.entry == 0 {
            return Err(Error::NotAProgram);
        }
        for block in &blocks {
            elf::map_segment(&mut mapper, offset, allocator, &block.bytes, block.address, block.bytes.len() as u64, true, false)?;
            add_private(&mut regions, block.address, block.address + block.bytes.len().next_multiple_of(PAGE_SIZE as usize) as u64);
        }
        add_private(&mut regions, STACK_END - STACK_LIMIT, STACK_END);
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
                regions: Some(regions),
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

/// Why a call failed: what the core said, or, where Windows tells things
/// apart that the core doesn't, the status itself.
#[derive(Clone, Copy)]
enum Failure {
    Core(Error),
    Status(u32),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        Failure::Core(error)
    }
}

fn syscall(frame: &mut SyscallFrame) -> u64 {
    let result = match frame.rax as u32 {
        NT_TERMINATE_PROCESS => terminate_process(frame.r10, frame.rdx as u32),
        NT_WRITE_FILE => write_file(frame),
        NT_PROTECT_VIRTUAL_MEMORY => virtual_memory::protect(frame),
        NT_VELORA_MAP_DLL => map_dll(frame.r10, frame.rdx),
        NT_ALLOCATE_VIRTUAL_MEMORY => virtual_memory::allocate(frame),
        NT_FREE_VIRTUAL_MEMORY => virtual_memory::free(frame),
        NT_QUERY_VIRTUAL_MEMORY => virtual_memory::query(frame),
        NT_READ_FILE => read_file(frame),
        NT_QUERY_VOLUME_INFORMATION_FILE => query_volume(frame),
        NT_VELORA_CONSOLE => console::control(frame.r10, frame.rdx as u32, frame.r8),
        NT_DELAY_EXECUTION => delay(frame.rdx),
        NT_CREATE_FILE => files::create(frame),
        NT_CLOSE => files::close(frame.r10),
        NT_QUERY_INFORMATION_FILE => files::query(frame),
        NT_SET_INFORMATION_FILE => files::set(frame),
        NT_QUERY_DIRECTORY_FILE => files::query_directory(frame),
        NT_FLUSH_BUFFERS_FILE => files::flush(frame.r10, frame.rdx),
        NT_QUERY_FULL_ATTRIBUTES_FILE => files::query_name(frame.r10, frame.rdx),
        NT_VELORA_NAME => files::change_name(frame.r10 as u32, frame.rdx, frame.r8),
        NT_QUERY_SYSTEM_TIME => query_time(frame.r10),
        NT_DUPLICATE_OBJECT => files::duplicate(frame),
        NT_CREATE_EVENT => threads::create_event(frame),
        NT_SET_EVENT => threads::change_event(frame.r10, frame.rdx, threads::Change::Set),
        NT_RESET_EVENT => threads::change_event(frame.r10, frame.rdx, threads::Change::Reset),
        NT_PULSE_EVENT => threads::change_event(frame.r10, frame.rdx, threads::Change::Pulse),
        NT_CREATE_MUTANT => threads::create_mutex(frame),
        NT_RELEASE_MUTANT => threads::release_mutex(frame.r10, frame.rdx),
        NT_CREATE_SEMAPHORE => threads::create_semaphore(frame),
        NT_RELEASE_SEMAPHORE => threads::release_semaphore(frame.r10, frame.rdx as u32, frame.r8),
        NT_OPEN_EVENT => threads::open(frame, Kind::Event { stays: false }),
        NT_OPEN_MUTANT => threads::open(frame, Kind::Mutex),
        NT_OPEN_SEMAPHORE => threads::open(frame, Kind::Semaphore { most: 0 }),
        NT_WAIT_FOR_SINGLE_OBJECT => threads::wait_for_one(frame.r10, frame.r8),
        NT_WAIT_FOR_MULTIPLE_OBJECTS => threads::wait_for_several(frame),
        NT_VELORA_CREATE_THREAD => threads::create_thread(frame),
        NT_TERMINATE_THREAD => threads::terminate(frame.r10, frame.rdx as u32),
        NT_SUSPEND_THREAD => threads::suspend(frame.r10, frame.rdx, true),
        NT_RESUME_THREAD => threads::suspend(frame.r10, frame.rdx, false),
        NT_QUERY_INFORMATION_THREAD => threads::query(frame),
        NT_SET_INFORMATION_THREAD => threads::set(frame),
        NT_OPEN_THREAD => threads::open_thread(frame),
        NT_YIELD_EXECUTION => {
            scheduler::yield_now();
            Ok(())
        }
        NT_GET_CURRENT_PROCESSOR_NUMBER => Err(Failure::Status(crate::this_core::number() as u32)),
        NT_VELORA_WAIT_ON_ADDRESS => threads::wait_on_address(frame.r10, frame.rdx, frame.r8, frame.r9),
        NT_VELORA_WAKE => threads::wake(frame.r10, frame.rdx as u32),
        NT_QUERY_PERFORMANCE_COUNTER => threads::query_counter(frame.r10, frame.rdx),
        NT_QUERY_OBJECT => threads::query_object(frame),
        NT_SET_INFORMATION_OBJECT => threads::set_object(frame),
        NT_QUERY_INFORMATION_PROCESS => threads::query_process(frame),
        NT_SET_INFORMATION_PROCESS => threads::set_process(frame),
        number => {
            crate::serial_println!("[windows] unknown call {}", number);
            Err(Failure::Core(Error::NoSuchCall))
        }
    };
    let result = match result {
        Ok(()) => status::SUCCESS as u64,
        // Stopped (Ctrl+Z) and continued, or killed, which the program
        // doesn't get to see. If it goes on, the call is made again.
        Err(Failure::Core(Error::InterruptedEarly)) => (-Error::InterruptedEarly) as u64,
        Err(Failure::Core(error)) => status::of(error) as u64,
        Err(Failure::Status(status)) => status as u64,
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

/// NtTerminateProcess(process, status). A process of 0 is for ending this
/// one's other threads.
fn terminate_process(process: u64, status: u32) -> Result<(), Failure> {
    if process == 0 {
        return threads::end_others();
    }
    if !is_self(process) {
        return Err(Error::NotOpen.into());
    }
    process::exit(threads::unix_code(status))
}

/// NtWriteFile(file, event, apc, apc_context, status_block, buffer, length,
/// offset, key): write at the file's own position, and wait until it's done.
fn write_file(frame: &SyscallFrame) -> Result<(), Failure> {
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    let status_block = stack_argument(frame, 0)?;
    let buffer = stack_argument(frame, 1)?;
    let length = stack_argument(frame, 2)? as u32 as u64;
    let offset = stack_argument(frame, 3)?;
    if frame.rdx != 0 || frame.r8 != 0 || offset != 0 {
        return Err(Error::NotSupported.into()); // to be told later, or a place in the file
    }
    if !user_range_ok(status_block, 16, true) {
        return Err(Error::BadAddress.into());
    }
    if !with_kernel_page_table(|| scheduler::fd_get(fd).is_some()) {
        return Err(Error::NotOpen.into());
    }

    let written = match crate::socket::write(fd, buffer, length) {
        Some(result) if result == -Error::InterruptedEarly => return Err(Error::InterruptedEarly.into()),
        Some(result) => u64::try_from(result).map_err(|_| Error::NoReader)?,
        // The handle is open: it's just not for writing.
        None => write_bytes(fd, buffer, length).map_err(|error| if error == Error::NotOpen { Error::AccessDenied } else { error })?,
    };
    if written > 0 && crate::inotify::watched() {
        with_kernel_page_table(|| file::tell(fd, crate::inotify::IN_MODIFY));
    }
    // IO_STATUS_BLOCK: the status, and how much was written.
    let mut done = [0; 16];
    done[8..].copy_from_slice(&written.to_le_bytes());
    Ok(write(status_block, &done)?)
}

/// NtReadFile: `write_file`'s arguments, the other way round. What the end of
/// the data is called depends on what it's the end of: a pipe nobody can
/// write to any more is broken.
fn read_file(frame: &SyscallFrame) -> Result<(), Failure> {
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    let status_block = stack_argument(frame, 0)?;
    let buffer = stack_argument(frame, 1)?;
    let length = stack_argument(frame, 2)? as u32 as u64;
    let offset = stack_argument(frame, 3)?;
    if frame.rdx != 0 || frame.r8 != 0 || offset != 0 {
        return Err(Error::NotSupported.into()); // as in write_file
    }
    // Checked first, so nothing is read and then lost.
    if !user_range_ok(status_block, 16, true) {
        return Err(Error::BadAddress.into());
    }
    if !with_kernel_page_table(|| scheduler::fd_get(fd).is_some()) {
        return Err(Error::NotOpen.into());
    }
    let read = match crate::socket::read(fd, buffer, length) {
        Some(result) if result == -Error::InterruptedEarly => return Err(Error::InterruptedEarly.into()),
        Some(result) => u64::try_from(result).map_err(|_| Error::NoReader)?,
        // The handle is open: it's just not for reading.
        None => descriptor::read(fd, buffer, length, true)
            .map_err(|error| if error == Error::NotOpen { Error::AccessDenied } else { error })?,
    };
    if read == 0 && length != 0 {
        let pipe = with_kernel_page_table(|| file::is_pipe(fd))?;
        return Err(Failure::Status(if pipe { status::PIPE_BROKEN } else { status::END_OF_FILE }));
    }
    let mut done = [0; 16];
    done[8..].copy_from_slice(&read.to_le_bytes());
    Ok(write(status_block, &done)?)
}

/// In units of 100 ns since 1601.
fn system_time(seconds: u64, nanos: u64) -> u64 {
    (seconds + TO_1970) * 10_000_000 + nanos / 100
}

/// NtQuerySystemTime(&time).
fn query_time(out: u64) -> Result<(), Failure> {
    let (seconds, nanos) = crate::time::now();
    Ok(write(out, &system_time(seconds, nanos).to_le_bytes())?)
}

/// NtDelayExecution(alertable, &time): sleep. The time is in units of 100 ns:
/// how long if it's negative, or until when, since the start of 1601.
fn delay(time: u64) -> Result<(), Failure> {
    let deadline = threads::deadline(time)?.ok_or(Error::BadAddress)?;
    let wait = scheduler::Wait::new(&[], Some(deadline));
    while crate::time::uptime_nanos() < deadline {
        // Only something that ends the program does this: a stop is over when
        // it returns.
        if process::interrupted() {
            return Err(Error::InterruptedEarly.into());
        }
        wait.sleep();
    }
    Ok(())
}

/// NtQueryVolumeInformationFile(file, status_block, buffer, length, class):
/// what kind of device a file is on. Only class 4, FILE_FS_DEVICE_INFORMATION.
fn query_volume(frame: &SyscallFrame) -> Result<(), Failure> {
    const NULL: u32 = 0x15;
    const CONSOLE: u32 = 0x50;
    const DISK: u32 = 0x07;
    const NAMED_PIPE: u32 = 0x11;
    const UNKNOWN: u32 = 0x22;
    let (status_block, buffer, length) = (frame.rdx, frame.r8, frame.r9 as u32);
    if stack_argument(frame, 0)? as u32 != 4 {
        return Err(Failure::Status(status::INVALID_INFO_CLASS));
    }
    if length < 8 {
        return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
    }
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    let device = with_kernel_page_table(|| {
        if file::terminal_of(fd).is_ok() {
            return Ok(CONSOLE);
        }
        let stat = file::fstat(fd)?;
        Ok::<_, Error>(match stat.kind() {
            crate::ext2::S_IFREG | crate::ext2::S_IFDIR | crate::ext2::S_IFBLK => DISK,
            crate::ext2::S_IFIFO | crate::ext2::S_IFSOCK => NAMED_PIPE,
            crate::ext2::S_IFCHR if stat.represents == file::makedev(1, 3) => NULL,
            _ => UNKNOWN,
        })
    })?;
    // DeviceType and Characteristics, which has nothing to say.
    write(buffer, &(device as u64).to_le_bytes())?;
    let mut done = [0; 16];
    done[8..].copy_from_slice(&8u64.to_le_bytes());
    Ok(write(status_block, &done)?)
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

/// NtVeloraMapDll(&name, &base): map the DLL called `name` (a UNICODE_STRING,
/// with no directory) and say where. Velora's own come first; then whatever
/// is beside the program, whatever the capitals.
fn map_dll(name: u64, base: u64) -> Result<(), Failure> {
    const LONGEST: usize = 255;
    let string: [u8; 16] = read(name)?;
    let length = u16::from_le_bytes([string[0], string[1]]) as usize;
    let buffer = u64::from_le_bytes(string[8..].try_into().unwrap());
    if length == 0 || length % 2 != 0 || length > LONGEST * 2 {
        return Err(Error::InvalidArgument.into());
    }
    let mut units = [0; LONGEST * 2];
    if !user_range_ok(buffer, length, false) || !user_range_ok(base, 8, true) {
        return Err(Error::BadAddress.into());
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
        let mut found = file::open_inode(&alloc::format!("{SYSTEM}/{lower}"));
        if matches!(found, Err(Error::NotFound))
            && let Some(path) = files::look_for(&alloc::format!("{beside}/{name}"))
        {
            found = file::open_inode(&path);
        }
        let dll = ElfFile::new(Source::File(found?));
        let image = pe::read(&dll)?;
        if !image.is_dll {
            return Err(Error::NotAProgram);
        }
        let regions = scheduler::current_regions().ok_or(Error::InvalidArgument)?;
        let mut regions = virtual_memory::lock(&regions);
        pe::map(&dll, &image, table, &mut regions)
    })?;
    Ok(write(base, &mapped.base.to_le_bytes())?)
}

#[test_case]
fn turns_handles_into_descriptors() {
    for fd in [0, 1, 2, 1000] {
        assert_eq!(descriptor_of(handle_of(fd)), Some(fd));
    }
    assert_eq!(descriptor_of(0), None);
    assert_eq!(descriptor_of(3), None);
}
