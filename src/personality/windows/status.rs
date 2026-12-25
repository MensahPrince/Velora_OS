// ============================================================
// personality/windows/status.rs
// The core's errors as Windows' native calls report them: an NTSTATUS,
// where 0 is success and 0xC....... an error. ntdll and kernel32 turn these
// into the numbers GetLastError gives (disk/windows/).
// ============================================================

use crate::error::Error;

pub const SUCCESS: u32 = 0;
pub const INVALID_INFO_CLASS: u32 = 0xC000_0003;
pub const INFO_LENGTH_MISMATCH: u32 = 0xC000_0004;
pub const ACCESS_VIOLATION: u32 = 0xC000_0005;
pub const INVALID_HANDLE: u32 = 0xC000_0008;
pub const INVALID_PARAMETER: u32 = 0xC000_000D;
pub const END_OF_FILE: u32 = 0xC000_0011;
pub const NO_MEMORY: u32 = 0xC000_0017;
pub const CONFLICTING_ADDRESSES: u32 = 0xC000_0018;
pub const UNABLE_TO_FREE_VM: u32 = 0xC000_001A;
pub const ALREADY_COMMITTED: u32 = 0xC000_0021;
pub const NOT_COMMITTED: u32 = 0xC000_002D;
pub const INVALID_PAGE_PROTECTION: u32 = 0xC000_0045;
pub const FREE_VM_NOT_AT_BASE: u32 = 0xC000_009F;
pub const MEMORY_NOT_ALLOCATED: u32 = 0xC000_00A0;
pub const COMMITMENT_LIMIT: u32 = 0xC000_012D;
pub const INVALID_SYSTEM_SERVICE: u32 = 0xC000_001C;
pub const ACCESS_DENIED: u32 = 0xC000_0022;
pub const OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
pub const INVALID_IMAGE_FORMAT: u32 = 0xC000_007B;
pub const DISK_FULL: u32 = 0xC000_007F;
pub const IO_DEVICE_ERROR: u32 = 0xC000_0185;
pub const NOT_SUPPORTED: u32 = 0xC000_00BB;
pub const FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
pub const INVALID_DEVICE_REQUEST: u32 = 0xC000_0010;
pub const OBJECT_NAME_INVALID: u32 = 0xC000_0033;
pub const OBJECT_NAME_COLLISION: u32 = 0xC000_0035;
pub const OBJECT_PATH_NOT_FOUND: u32 = 0xC000_003A;
pub const OBJECT_PATH_SYNTAX_BAD: u32 = 0xC000_003B;
pub const SHARING_VIOLATION: u32 = 0xC000_0043;
pub const NOT_SAME_DEVICE: u32 = 0xC000_00D4;
pub const DIRECTORY_NOT_EMPTY: u32 = 0xC000_0101;
pub const NOT_A_DIRECTORY: u32 = 0xC000_0103;
pub const NAME_TOO_LONG: u32 = 0xC000_0106;
pub const TOO_MANY_OPENED_FILES: u32 = 0xC000_011F;
pub const FILE_TOO_LARGE: u32 = 0xC000_0904;
pub const NO_MORE_FILES: u32 = 0x8000_0006;
pub const PIPE_BROKEN: u32 = 0xC000_014B;
pub const UNSUCCESSFUL: u32 = 0xC000_0001;
pub const OBJECT_TYPE_MISMATCH: u32 = 0xC000_0024;
pub const INVALID_CID: u32 = 0xC000_000B;
pub const INVALID_PARAMETER_MIX: u32 = 0xC000_0030;
pub const MUTANT_NOT_OWNED: u32 = 0xC000_0046;
pub const SEMAPHORE_LIMIT_EXCEEDED: u32 = 0xC000_0047;
pub const SUSPEND_COUNT_EXCEEDED: u32 = 0xC000_004A;
pub const THREAD_IS_TERMINATING: u32 = 0xC000_004B;

// These aren't errors, but say more than that it worked.
/// The first of 64: which object it was.
pub const WAIT_0: u32 = 0;
pub const ABANDONED_WAIT_0: u32 = 0x80;
pub const TIMEOUT: u32 = 0x102;
/// It was there already, and has been opened.
pub const OBJECT_NAME_EXISTS: u32 = 0x4000_0000;

pub fn of(error: Error) -> u32 {
    match error {
        Error::NotPermitted | Error::AccessDenied => ACCESS_DENIED,
        Error::NotFound | Error::NotADirectory => OBJECT_NAME_NOT_FOUND,
        Error::NotOpen => INVALID_HANDLE,
        Error::NotAProgram => INVALID_IMAGE_FORMAT,
        Error::OutOfMemory => NO_MEMORY,
        Error::BadAddress => ACCESS_VIOLATION,
        Error::InvalidArgument => INVALID_PARAMETER,
        Error::NameTooLong => NAME_TOO_LONG,
        Error::AlreadyExists => OBJECT_NAME_COLLISION,
        Error::NotEmpty => DIRECTORY_NOT_EMPTY,
        Error::OtherFilesystem => NOT_SAME_DEVICE,
        Error::TooManyLinksFollowed => OBJECT_PATH_NOT_FOUND,
        Error::Busy | Error::Running => SHARING_VIOLATION,
        Error::TooManyOpen => TOO_MANY_OPENED_FILES,
        Error::FileTooLarge => FILE_TOO_LARGE,
        Error::NoPosition => INVALID_DEVICE_REQUEST,
        Error::IsADirectory => FILE_IS_A_DIRECTORY,
        Error::DeviceFailed => IO_DEVICE_ERROR,
        Error::DiskFull => DISK_FULL,
        Error::ReadOnly => ACCESS_DENIED,
        Error::NoReader => PIPE_BROKEN,
        Error::NoSuchCall => INVALID_SYSTEM_SERVICE,
        Error::NotSupported => NOT_SUPPORTED,
        _ => UNSUCCESSFUL,
    }
}
