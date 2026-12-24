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

/// How a system call went.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct Status(pub u32);

impl Status {
    pub const SUCCESS: Status = Status(0);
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
    pub const IO_DEVICE_ERROR: Status = Status(0xC000_0185);

    pub fn worked(self) -> bool {
        self == Status::SUCCESS
    }
}

/// What GetLastError gives.
pub mod error {
    pub const INVALID_HANDLE: u32 = 6;
    pub const NOT_ENOUGH_MEMORY: u32 = 8;
    pub const NOT_SUPPORTED: u32 = 50;
    pub const INVALID_PARAMETER: u32 = 87;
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

/// IO_STATUS_BLOCK: how a read or write went, and for how many bytes.
#[repr(C)]
pub struct IoStatus {
    pub status: u64,
    pub information: u64,
}

/// The parts of RTL_USER_PROCESS_PARAMETERS that are used here.
#[repr(C)]
pub struct Parameters {
    unused1: [u8; 0x20],
    pub standard_input: Handle, // 0x20
    pub standard_output: Handle,
    pub standard_error: Handle,
    unused2: [u8; 0x60 - 0x38],
    pub image_path_name: UnicodeString, // 0x60
    pub command_line: UnicodeString,    // 0x70
    pub environment: *mut u16,          // 0x80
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
}

const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(Parameters, standard_input) == 0x20);
    assert!(offset_of!(Parameters, image_path_name) == 0x60);
    assert!(offset_of!(Parameters, environment) == 0x80);
    assert!(offset_of!(Peb, image_base_address) == 0x10);
    assert!(offset_of!(Peb, process_parameters) == 0x20);
    assert!(offset_of!(Peb, process_heap) == 0x30);
};

/// The process's block. Its address is in the thread's, which GS points at.
pub fn peb() -> *mut Peb {
    let peb;
    // SAFETY: the kernel sets GS and that field before a thread runs.
    unsafe { core::arch::asm!("mov {}, gs:[0x60]", out(reg) peb, options(nostack, preserves_flags, readonly)) };
    peb
}

/// The program's parameters.
pub fn parameters() -> *mut Parameters {
    // SAFETY: the kernel makes both blocks, and they stay.
    unsafe { (*peb()).process_parameters }
}
