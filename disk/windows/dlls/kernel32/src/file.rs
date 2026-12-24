// ============================================================
// file.rs
// Reading and writing files, pipes and the console.
// ============================================================

use crate::ntdll::*;
use crate::{Bool, GetStdHandle, SetLastError, console, worked};
use core::ffi::c_void;
use core::ptr::{null, null_mut};
use nt::{Handle, IoStatus, Status, error};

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

/// Read once: what's there, up to `length`, waiting if there's nothing yet.
/// 0 at the end of a file.
pub unsafe fn read(file: Handle, buffer: *mut u8, length: u32) -> Result<u32, Status> {
    let mut done = IoStatus { status: 0, information: 0 };
    // SAFETY: the caller's buffer, which the kernel checks.
    let status =
        unsafe { NtReadFile(file, null_mut(), null_mut(), null_mut(), &mut done, buffer, length, null(), null()) };
    match status {
        Status::SUCCESS => Ok(done.information as u32),
        Status::END_OF_FILE => Ok(0),
        _ => Err(status),
    }
}

/// As with WriteFile, `count` may be NULL and `overlapped` has to be. At the
/// end of a file it works, with nothing read; at the end of a pipe it fails,
/// with ERROR_BROKEN_PIPE.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ReadFile(
    file: Handle,
    buffer: *mut u8,
    length: u32,
    count: *mut u32,
    overlapped: *mut u8,
) -> Bool {
    // SAFETY: the caller's buffers.
    unsafe {
        if !count.is_null() {
            *count = 0;
        }
        if !overlapped.is_null() {
            SetLastError(error::NOT_SUPPORTED);
            return 0;
        }
        let read = match console::keyboard(file) {
            Some(keyboard) => keyboard.read_bytes(buffer, length),
            None => read(file, buffer, length),
        };
        match read {
            Ok(read) => {
                if !count.is_null() {
                    *count = read;
                }
                1
            }
            Err(status) => worked(status) as Bool,
        }
    }
}

/// FILE_TYPE_DISK, FILE_TYPE_CHAR (the console and other devices) or
/// FILE_TYPE_PIPE; or 0, FILE_TYPE_UNKNOWN, if it's no handle.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetFileType(mut file: Handle) -> u32 {
    const DEVICE_INFORMATION: u32 = 4;
    // It also takes what GetStdHandle does: 32 bits, so -10 is 0xFFFFFFF6.
    if (0xFFFF_FFF4..=0xFFFF_FFF6).contains(&(file as u64)) {
        file = GetStdHandle(file as u32);
    }
    let mut done = IoStatus { status: 0, information: 0 };
    let mut device = [0u32; 2]; // the type, and what's special about it
    // SAFETY: both are as large as they should be.
    let status = unsafe {
        NtQueryVolumeInformationFile(file, &mut done, device.as_mut_ptr().cast::<c_void>(), 8, DEVICE_INFORMATION)
    };
    if !worked(status) {
        return 0;
    }
    match device[0] {
        0x11 => 3,        // FILE_DEVICE_NAMED_PIPE, which sockets are too
        0x15 | 0x22 | 0x50 => 2, // the null device, an unknown one, the console
        _ => 1,
    }
}
