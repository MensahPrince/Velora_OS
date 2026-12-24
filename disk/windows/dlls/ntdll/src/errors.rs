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
        Status::OBJECT_NAME_NOT_FOUND => 2, // ERROR_FILE_NOT_FOUND
        Status::FILE_IS_A_DIRECTORY | Status::ALREADY_COMMITTED | Status::ACCESS_DENIED => 5, // ERROR_ACCESS_DENIED
        Status::INVALID_HANDLE => 6,        // ERROR_INVALID_HANDLE
        Status::NO_MEMORY => 8,             // ERROR_NOT_ENOUGH_MEMORY
        Status::INFO_LENGTH_MISMATCH => 24, // ERROR_BAD_LENGTH
        Status::END_OF_FILE => 38,          // ERROR_HANDLE_EOF
        Status::NOT_SUPPORTED => 50,        // ERROR_NOT_SUPPORTED
        Status::INVALID_INFO_CLASS
        | Status::INVALID_PAGE_PROTECTION
        | Status::UNABLE_TO_FREE_VM
        | Status::INVALID_PARAMETER => 87, // ERROR_INVALID_PARAMETER
        Status::PIPE_BROKEN => 109,          // ERROR_BROKEN_PIPE
        Status::DISK_FULL => 112,            // ERROR_DISK_FULL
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
