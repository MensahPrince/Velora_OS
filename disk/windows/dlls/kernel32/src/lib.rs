// ============================================================
// kernel32
// Velora's kernel32.dll: the functions Windows programs call for the most
// basic things. Each is made of ntdll.dll's, and some just are ntdll.dll's by
// another name: those are in build.rs. There are only a few so far; a program
// that needs another is told which (see ntdll's loader.rs).
// ============================================================

#![no_std]

extern crate alloc;

mod console;
mod directory;
mod file;
mod memory;
mod ntdll;
mod open;
mod path;
mod slots;
mod text;
mod time;

use core::ffi::c_void;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};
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
pub extern "system" fn GetCurrentProcess() -> Handle {
    THIS_PROCESS
}

/// Only this process can be ended.
#[unsafe(no_mangle)]
pub extern "system" fn TerminateProcess(process: Handle, code: u32) -> Bool {
    // SAFETY: if it works, nothing is used after it.
    worked(unsafe { NtTerminateProcess(process, Status(code)) }) as Bool
}

/// What every 64-bit processor has: SSE, SSE2 and the like. Not
/// PF_FASTFAIL_AVAILABLE, 23, which Velora has nothing for.
#[unsafe(no_mangle)]
pub extern "system" fn IsProcessorFeaturePresent(feature: u32) -> Bool {
    matches!(feature, 2 | 3 | 6 | 8 | 9 | 10) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn GetCommandLineW() -> *mut u16 {
    // SAFETY: the kernel made the parameters.
    unsafe { (*nt::parameters()).command_line.buffer }
}

#[unsafe(no_mangle)]
pub extern "system" fn SetStdHandle(which: u32, handle: Handle) -> Bool {
    // SAFETY: as above, and it's the program's to change.
    let parameters = unsafe { &mut *nt::parameters() };
    match which as i32 {
        -10 => parameters.standard_input = handle,
        -11 => parameters.standard_output = handle,
        -12 => parameters.standard_error = handle,
        _ => {
            SetLastError(error::INVALID_HANDLE);
            return 0;
        }
    }
    1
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

/// Sleep for so many milliseconds, or for ever if it's INFINITE.
#[unsafe(no_mangle)]
pub extern "system" fn Sleep(milliseconds: u32) {
    let time = if milliseconds == u32::MAX { i64::MIN } else { -(milliseconds as i64) * 10_000 };
    // SAFETY: `time` is where it says.
    unsafe { NtDelayExecution(0, &time) };
}

/// What the program wants called when it crashes. It's only kept: that takes
/// exceptions, which Velora doesn't have for Windows programs yet.
static LAST_RESORT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// The one there was before.
#[unsafe(no_mangle)]
pub extern "system" fn SetUnhandledExceptionFilter(filter: *mut c_void) -> *mut c_void {
    LAST_RESORT.swap(filter, Relaxed)
}
