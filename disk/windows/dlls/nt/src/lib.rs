// ============================================================
// nt
// What Velora's Windows DLLs share: Windows' types and numbers, and the
// blocks the kernel makes for a process. src/personality/windows/ in the
// kernel is the other side.
//
// Types and functions that programs see have Windows' names. The rest are
// named as in the rest of Velora.
// ============================================================

#![no_std]

use core::ffi::c_void;

pub type Handle = *mut c_void;

/// This process, wherever a call asks for one.
pub const THIS_PROCESS: Handle = -1isize as Handle;
/// The thread that asks.
pub const THIS_THREAD: Handle = -2isize as Handle;

/// How a system call went.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct Status(pub u32);

impl Status {
    pub const SUCCESS: Status = Status(0);
    /// A wait's first object, whose last owner ended without giving it back.
    pub const ABANDONED: Status = Status(0x80);
    pub const TIMEOUT: Status = Status(0x102);
    pub const PENDING: Status = Status(0x103);
    /// There was one of that name already, and it's been opened.
    pub const OBJECT_NAME_EXISTS: Status = Status(0x4000_0000);
    pub const UNSUCCESSFUL: Status = Status(0xC000_0001);
    pub const INVALID_CID: Status = Status(0xC000_000B);
    pub const OBJECT_TYPE_MISMATCH: Status = Status(0xC000_0024);
    pub const INVALID_PARAMETER_MIX: Status = Status(0xC000_0030);
    pub const MUTANT_NOT_OWNED: Status = Status(0xC000_0046);
    pub const SEMAPHORE_LIMIT_EXCEEDED: Status = Status(0xC000_0047);
    pub const SUSPEND_COUNT_EXCEEDED: Status = Status(0xC000_004A);
    pub const THREAD_IS_TERMINATING: Status = Status(0xC000_004B);
    pub const FATAL_APP_EXIT: Status = Status(0x4000_0015);
    pub const INVALID_INFO_CLASS: Status = Status(0xC000_0003);
    pub const INFO_LENGTH_MISMATCH: Status = Status(0xC000_0004);
    pub const ACCESS_VIOLATION: Status = Status(0xC000_0005);
    pub const INVALID_HANDLE: Status = Status(0xC000_0008);
    pub const INVALID_PARAMETER: Status = Status(0xC000_000D);
    pub const END_OF_FILE: Status = Status(0xC000_0011);
    pub const NO_MEMORY: Status = Status(0xC000_0017);
    pub const CONFLICTING_ADDRESSES: Status = Status(0xC000_0018);
    pub const UNABLE_TO_FREE_VM: Status = Status(0xC000_001A);
    pub const ALREADY_COMMITTED: Status = Status(0xC000_0021);
    pub const ACCESS_DENIED: Status = Status(0xC000_0022);
    pub const NOT_COMMITTED: Status = Status(0xC000_002D);
    pub const OBJECT_NAME_NOT_FOUND: Status = Status(0xC000_0034);
    pub const INVALID_PAGE_PROTECTION: Status = Status(0xC000_0045);
    pub const INVALID_IMAGE_FORMAT: Status = Status(0xC000_007B);
    pub const DISK_FULL: Status = Status(0xC000_007F);
    pub const FREE_VM_NOT_AT_BASE: Status = Status(0xC000_009F);
    pub const MEMORY_NOT_ALLOCATED: Status = Status(0xC000_00A0);
    pub const FILE_IS_A_DIRECTORY: Status = Status(0xC000_00BA);
    pub const NOT_SUPPORTED: Status = Status(0xC000_00BB);
    pub const COMMITMENT_LIMIT: Status = Status(0xC000_012D);
    pub const DLL_NOT_FOUND: Status = Status(0xC000_0135);
    pub const ORDINAL_NOT_FOUND: Status = Status(0xC000_0138);
    pub const ENTRYPOINT_NOT_FOUND: Status = Status(0xC000_0139);
    pub const DLL_INIT_FAILED: Status = Status(0xC000_0142);
    pub const PIPE_BROKEN: Status = Status(0xC000_014B);
    pub const INVALID_DEVICE_REQUEST: Status = Status(0xC000_0010);
    pub const OBJECT_NAME_INVALID: Status = Status(0xC000_0033);
    pub const OBJECT_NAME_COLLISION: Status = Status(0xC000_0035);
    pub const OBJECT_PATH_NOT_FOUND: Status = Status(0xC000_003A);
    pub const OBJECT_PATH_SYNTAX_BAD: Status = Status(0xC000_003B);
    pub const SHARING_VIOLATION: Status = Status(0xC000_0043);
    pub const NOT_SAME_DEVICE: Status = Status(0xC000_00D4);
    pub const DIRECTORY_NOT_EMPTY: Status = Status(0xC000_0101);
    pub const NOT_A_DIRECTORY: Status = Status(0xC000_0103);
    pub const NAME_TOO_LONG: Status = Status(0xC000_0106);
    pub const TOO_MANY_OPENED_FILES: Status = Status(0xC000_011F);
    pub const FILE_TOO_LARGE: Status = Status(0xC000_0904);
    pub const NO_MORE_FILES: Status = Status(0x8000_0006);
    pub const IO_DEVICE_ERROR: Status = Status(0xC000_0185);

    pub fn worked(self) -> bool {
        self == Status::SUCCESS
    }
}

/// What GetLastError gives.
pub mod error {
    pub const FILE_NOT_FOUND: u32 = 2;
    pub const PATH_NOT_FOUND: u32 = 3;
    pub const INVALID_HANDLE: u32 = 6;
    pub const NOT_ENOUGH_MEMORY: u32 = 8;
    pub const NOT_SUPPORTED: u32 = 50;
    pub const FILE_EXISTS: u32 = 80;
    pub const INVALID_PARAMETER: u32 = 87;
    pub const INSUFFICIENT_BUFFER: u32 = 122;
    pub const NEGATIVE_SEEK: u32 = 131;
    pub const ALREADY_EXISTS: u32 = 183;
    pub const NO_MORE_ITEMS: u32 = 259;
    pub const NO_UNICODE_TRANSLATION: u32 = 1113;
}

/// How memory may be used: PAGE_READONLY and the others.
pub mod page {
    pub const READONLY: u32 = 0x02;
    pub const READWRITE: u32 = 0x04;
    pub const EXECUTE_READ: u32 = 0x20;
    pub const EXECUTE_READWRITE: u32 = 0x40;
}

/// What to do with addresses: MEM_COMMIT and the others.
pub mod mem {
    pub const COMMIT: u32 = 0x1000;
    pub const RESERVE: u32 = 0x2000;
    pub const RELEASE: u32 = 0x8000;
}

/// HEAP_NO_SERIALIZE and the others.
pub mod heap {
    pub const NO_SERIALIZE: u32 = 0x01;
    pub const ZERO_MEMORY: u32 = 0x08;
    pub const REALLOC_IN_PLACE_ONLY: u32 = 0x10;
    pub const CREATE_ENABLE_EXECUTE: u32 = 0x4_0000;
}

/// UNICODE_STRING. The lengths are in bytes, without the NUL and with it.
#[repr(C)]
pub struct UnicodeString {
    pub length: u16,
    pub maximum_length: u16,
    pub buffer: *mut u16,
}

/// ANSI_STRING: the same with bytes.
#[repr(C)]
pub struct AnsiString {
    pub length: u16,
    pub maximum_length: u16,
    pub buffer: *const u8,
}

/// RTL_CRITICAL_SECTION. Programs have these in their own memory.
#[repr(C)]
pub struct CriticalSection {
    pub debug: *mut c_void,
    /// -1 if nobody has it.
    pub lock_count: i32,
    pub recursion_count: i32,
    /// The number of the thread that has it, or 0.
    pub owner: u64,
    pub semaphore: *mut c_void,
    pub spin_count: u64,
}

const _: () = assert!(size_of::<CriticalSection>() == 40);

impl CriticalSection {
    pub const FREE: CriticalSection = CriticalSection {
        debug: core::ptr::null_mut(),
        lock_count: -1,
        recursion_count: 0,
        owner: 0,
        semaphore: core::ptr::null_mut(),
        spin_count: 0,
    };
}

/// IO_STATUS_BLOCK: how a read or write went, and for how many bytes.
#[repr(C)]
pub struct IoStatus {
    pub status: u64,
    pub information: u64,
}

/// OBJECT_ATTRIBUTES: what to open.
#[repr(C)]
pub struct ObjectAttributes {
    pub length: u32,
    pub root: Handle,
    pub name: *const UnicodeString,
    /// OBJ_INHERIT is 2.
    pub attributes: u32,
    pub security: *const c_void,
    pub quality: *const c_void,
}

/// The parts of RTL_USER_PROCESS_PARAMETERS that are used here.
#[repr(C)]
pub struct Parameters {
    unused1: [u8; 0x20],
    pub standard_input: Handle, // 0x20
    pub standard_output: Handle,
    pub standard_error: Handle,
    pub current_directory: UnicodeString, // 0x38
    unused2: [u8; 0x60 - 0x48],
    pub image_path_name: UnicodeString, // 0x60
    pub command_line: UnicodeString,    // 0x70
    pub environment: *mut u16,          // 0x80
}

/// How many slots TlsAlloc has: those in the thread's block, and more in
/// memory of their own.
pub const TLS_SLOTS: usize = 64;
pub const TLS_MORE_SLOTS: usize = 1024;

/// The parts of the thread's block (TEB) that are used here.
#[repr(C)]
pub struct Teb {
    unused1: [u8; 0x40],
    pub process_id: u64, // 0x40
    pub thread_id: u64,
    unused5: [u8; 8],
    /// For each program or DLL with thread-local variables, where this
    /// thread's are.
    pub thread_locals: *mut *mut u8, // 0x58
    pub peb: *mut Peb,
    unused2: [u8; 0x1480 - 0x68],
    pub tls_slots: [*mut c_void; TLS_SLOTS], // 0x1480
    unused3: [u8; 0x1780 - 0x1680],
    pub tls_more_slots: *mut *mut c_void, // 0x1780
    unused4: [u8; 0x17C8 - 0x1788],
    /// ntdll's own.
    pub fls_values: *mut c_void, // 0x17C8
}

/// The parts of the process's block (PEB) that are used here.
#[repr(C)]
pub struct Peb {
    unused1: [u8; 0x10],
    pub image_base_address: *mut u8, // 0x10
    unused2: usize,
    pub process_parameters: *mut Parameters, // 0x20
    unused3: usize,
    pub process_heap: Handle, // 0x30
    unused4: [u8; 0x80 - 0x38],
    /// Which of the slots are taken, a bit for each.
    pub tls_taken: [u32; TLS_SLOTS / 32], // 0x80
    unused5: [u8; 0xB8 - 0x88],
    pub number_of_processors: u32, // 0xB8
    unused6: [u8; 0x240 - 0xBC],
    pub tls_more_taken: [u32; TLS_MORE_SLOTS / 32], // 0x240
}

const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(Parameters, standard_input) == 0x20);
    assert!(size_of::<ObjectAttributes>() == 48);
    assert!(offset_of!(Parameters, current_directory) == 0x38);
    assert!(offset_of!(Parameters, image_path_name) == 0x60);
    assert!(offset_of!(Parameters, environment) == 0x80);
    assert!(offset_of!(Peb, image_base_address) == 0x10);
    assert!(offset_of!(Peb, process_parameters) == 0x20);
    assert!(offset_of!(Peb, process_heap) == 0x30);
    assert!(offset_of!(Peb, tls_taken) == 0x80);
    assert!(offset_of!(Peb, tls_more_taken) == 0x240);
    assert!(offset_of!(Peb, number_of_processors) == 0xB8);
    assert!(offset_of!(Teb, thread_id) == 0x48);
    assert!(offset_of!(Teb, thread_locals) == 0x58);
    assert!(offset_of!(Teb, tls_slots) == 0x1480);
    assert!(offset_of!(Teb, tls_more_slots) == 0x1780);
    assert!(offset_of!(Teb, fls_values) == 0x17C8);
};

/// The thread's block. GS points at it, and it has its own address.
pub fn teb() -> *mut Teb {
    let teb;
    // SAFETY: the kernel sets GS and that field before a thread runs.
    unsafe { core::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, preserves_flags, readonly)) };
    teb
}

/// The process's block.
pub fn peb() -> *mut Peb {
    // SAFETY: the kernel makes both.
    unsafe { (*teb()).peb }
}

/// The program's parameters.
pub fn parameters() -> *mut Parameters {
    // SAFETY: the kernel makes both blocks, and they stay.
    unsafe { (*peb()).process_parameters }
}
