// ============================================================
// errors.rs
// The thread's last error, and which one a system call's status stands for.
// ============================================================

use core::arch::asm;
use nt::Status;

/// It's in the thread's block, which GS points at.
#[unsafe(no_mangle)]
pub extern "system" fn RtlGetLastWin32Error() -> u32 {
    let error;
    // SAFETY: GS points at the thread's block as long as it runs.
    unsafe { asm!("mov {:e}, gs:[0x68]", out(reg) error, options(nostack, preserves_flags, readonly)) };
    error
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlSetLastWin32Error(error: u32) {
    // SAFETY: as above.
    unsafe { asm!("mov gs:[0x68], {:e}", in(reg) error, options(nostack, preserves_flags)) };
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlNtStatusToDosError(status: Status) -> u32 {
    match status {
        Status::SUCCESS => 0,
        Status::INVALID_DEVICE_REQUEST => 1, // ERROR_INVALID_FUNCTION
        Status::OBJECT_NAME_NOT_FOUND => 2,  // ERROR_FILE_NOT_FOUND
        Status::OBJECT_PATH_NOT_FOUND => 3,  // ERROR_PATH_NOT_FOUND
        Status::TOO_MANY_OPENED_FILES => 4,  // ERROR_TOO_MANY_OPEN_FILES
        Status::FILE_IS_A_DIRECTORY
        | Status::ALREADY_COMMITTED
        | Status::THREAD_IS_TERMINATING
        | Status::ACCESS_DENIED => 5, // ERROR_ACCESS_DENIED
        Status::INVALID_HANDLE | Status::OBJECT_TYPE_MISMATCH => 6, // ERROR_INVALID_HANDLE
        Status::NO_MEMORY => 8,             // ERROR_NOT_ENOUGH_MEMORY
        Status::NOT_SAME_DEVICE => 17,      // ERROR_NOT_SAME_DEVICE
        Status::NO_MORE_FILES => 18,        // ERROR_NO_MORE_FILES
        Status::SHARING_VIOLATION => 32,    // ERROR_SHARING_VIOLATION
        Status::INFO_LENGTH_MISMATCH => 24, // ERROR_BAD_LENGTH
        Status::END_OF_FILE => 38,          // ERROR_HANDLE_EOF
        Status::NOT_SUPPORTED => 50,        // ERROR_NOT_SUPPORTED
        Status::INVALID_INFO_CLASS
        | Status::INVALID_PAGE_PROTECTION
        | Status::UNABLE_TO_FREE_VM
        | Status::INVALID_CID
        | Status::INVALID_PARAMETER_MIX
        | Status::INVALID_PARAMETER => 87, // ERROR_INVALID_PARAMETER
        Status::PIPE_BROKEN => 109,          // ERROR_BROKEN_PIPE
        Status::DISK_FULL => 112,            // ERROR_DISK_FULL
        Status::OBJECT_NAME_INVALID => 123,  // ERROR_INVALID_NAME
        Status::SEMAPHORE_LIMIT_EXCEEDED => 298, // ERROR_TOO_MANY_POSTS
        Status::MUTANT_NOT_OWNED => 288,     // ERROR_NOT_OWNER
        Status::SUSPEND_COUNT_EXCEEDED => 156, // ERROR_SIGNAL_REFUSED
        Status::TIMEOUT => 1460,             // ERROR_TIMEOUT
        Status::UNSUCCESSFUL => 31,          // ERROR_GEN_FAILURE
        Status::DIRECTORY_NOT_EMPTY => 145,  // ERROR_DIR_NOT_EMPTY
        Status::OBJECT_PATH_SYNTAX_BAD => 161, // ERROR_BAD_PATHNAME
        Status::OBJECT_NAME_COLLISION | Status::OBJECT_NAME_EXISTS => 183, // ERROR_ALREADY_EXISTS
        Status::NAME_TOO_LONG => 206,        // ERROR_FILENAME_EXCED_RANGE
        Status::FILE_TOO_LARGE => 223,       // ERROR_FILE_TOO_LARGE
        Status::NOT_A_DIRECTORY => 267,      // ERROR_DIRECTORY
        Status::INVALID_IMAGE_FORMAT => 193, // ERROR_BAD_EXE_FORMAT
        Status::CONFLICTING_ADDRESSES
        | Status::NOT_COMMITTED
        | Status::FREE_VM_NOT_AT_BASE
        | Status::MEMORY_NOT_ALLOCATED => 487, // ERROR_INVALID_ADDRESS
        Status::ACCESS_VIOLATION => 998,       // ERROR_NOACCESS
        Status::IO_DEVICE_ERROR => 1117,       // ERROR_IO_DEVICE
        Status::COMMITMENT_LIMIT => 1455,      // ERROR_COMMITMENT_LIMIT
        _ => 317,                              // ERROR_MR_MID_NOT_FOUND: no number for it
    }
}
