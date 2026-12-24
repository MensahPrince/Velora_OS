// ============================================================
// kernel32
// Velora's kernel32.dll: the functions Windows programs call for the most
// basic things. Each is made of ntdll.dll's, and some just are ntdll.dll's by
// another name: those are in build.rs. There are only a few so far; a program
// that needs another is told which (see ntdll's loader.rs).
// ============================================================

#![no_std]

mod console;
mod file;
mod memory;
mod ntdll;
mod slots;

use ntdll::*;
use nt::{Handle, Status, THIS_PROCESS, error};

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
