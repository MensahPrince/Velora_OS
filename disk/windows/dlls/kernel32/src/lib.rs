// ============================================================
// kernel32
// Velora's kernel32.dll: the functions Windows programs call for the most
// basic things. Each is made of ntdll.dll's, and some just are ntdll.dll's by
// another name: those are in build.rs. There are only a few so far; a program
// that needs another is told which (see ntdll's loader.rs).
// ============================================================

#![no_std]

mod memory;
mod ntdll;

use core::ptr::{null, null_mut};
use ntdll::*;
use nt::{Handle, IoStatus, Status, THIS_PROCESS, error};

/// A mistake in here.
#[panic_handler]
fn panicked(_: &core::panic::PanicInfo) -> ! {
    loop {
        // SAFETY: nothing is used after it.
        unsafe { NtTerminateProcess(THIS_PROCESS, Status::FATAL_APP_EXIT) };
    }
}

/// What functions here answer: TRUE or FALSE.
type Bool = i32;

const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

/// Whether it worked. If not, that's the last error.
fn worked(status: Status) -> bool {
    if !status.worked() {
        SetLastError(RtlNtStatusToDosError(status));
    }
    status.worked()
}

#[unsafe(no_mangle)]
pub extern "system" fn GetLastError() -> u32 {
    RtlGetLastWin32Error()
}

#[unsafe(no_mangle)]
pub extern "system" fn SetLastError(error: u32) {
    RtlSetLastWin32Error(error)
}

#[unsafe(no_mangle)]
pub extern "system" fn ExitProcess(code: u32) -> ! {
    RtlExitUserProcess(Status(code))
}

#[unsafe(no_mangle)]
pub extern "system" fn GetCommandLineW() -> *mut u16 {
    // SAFETY: the kernel made the parameters.
    unsafe { (*nt::parameters()).command_line.buffer }
}

#[unsafe(no_mangle)]
pub extern "system" fn GetStdHandle(which: u32) -> Handle {
    // SAFETY: as above.
    let parameters = unsafe { &*nt::parameters() };
    match which as i32 {
        -10 => parameters.standard_input,
        -11 => parameters.standard_output,
        -12 => parameters.standard_error,
        _ => {
            SetLastError(error::INVALID_HANDLE);
            INVALID_HANDLE_VALUE
        }
    }
}

/// `written` may be NULL. `overlapped`, for going on while it's written,
/// has to be.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn WriteFile(
    file: Handle,
    buffer: *const u8,
    length: u32,
    written: *mut u32,
    overlapped: *mut u8,
) -> Bool {
    let mut total = 0;
    // SAFETY: the caller's buffers, which the kernel checks.
    unsafe {
        if !written.is_null() {
            *written = 0;
        }
        if !overlapped.is_null() {
            SetLastError(error::NOT_SUPPORTED);
            return 0;
        }
        loop {
            let mut done = IoStatus { status: 0, information: 0 };
            let rest = buffer.wrapping_add(total as usize);
            let status =
                NtWriteFile(file, null_mut(), null_mut(), null_mut(), &mut done, rest, length - total, null(), null());
            if !worked(status) {
                return 0;
            }
            // Less than was asked if it was interrupted: then the rest.
            total += done.information as u32;
            if !written.is_null() {
                *written = total;
            }
            if total >= length {
                return 1;
            }
        }
    }
}
