// ============================================================
// errors.rs
// errno, which each thread has its own of, and what its numbers mean.
// ============================================================

use crate::kernel32::*;
use crate::{memory, stream};
use alloc::vec::Vec;
use core::ffi::{CStr, c_void};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

pub const ENOENT: i32 = 2;
pub const EBADF: i32 = 9;
pub const EAGAIN: i32 = 11;
pub const ENOMEM: i32 = 12;
pub const EACCES: i32 = 13;
pub const EFAULT: i32 = 14;
pub const EEXIST: i32 = 17;
pub const EXDEV: i32 = 18;
pub const EINVAL: i32 = 22;
pub const EMFILE: i32 = 24;
pub const ENOSPC: i32 = 28;
pub const EPIPE: i32 = 32;
pub const ERANGE: i32 = 34;
pub const ENOTEMPTY: i32 = 41;

/// In a numbered order: strerror(0) and on.
const MESSAGES: [&CStr; 43] = [
    c"No error",
    c"Operation not permitted",
    c"No such file or directory",
    c"No such process",
    c"Interrupted function call",
    c"Input/output error",
    c"No such device or address",
    c"Arg list too long",
    c"Exec format error",
    c"Bad file descriptor",
    c"No child processes",
    c"Resource temporarily unavailable",
    c"Not enough space",
    c"Permission denied",
    c"Bad address",
    c"Unknown error",
    c"Resource device",
    c"File exists",
    c"Improper link",
    c"No such device",
    c"Not a directory",
    c"Is a directory",
    c"Invalid argument",
    c"Too many open files in system",
    c"Too many open files",
    c"Inappropriate I/O control operation",
    c"Unknown error",
    c"File too large",
    c"No space left on device",
    c"Invalid seek",
    c"Read-only file system",
    c"Too many links",
    c"Broken pipe",
    c"Domain error",
    c"Result too large",
    c"Unknown error",
    c"Resource deadlock avoided",
    c"Unknown error",
    c"Filename too long",
    c"No locks available",
    c"Function not implemented",
    c"Directory not empty",
    c"Illegal byte sequence",
];

/// The slot each thread's errno is in, and 1 more: 0 is none.
static SLOT: AtomicU32 = AtomicU32::new(0);
/// For a thread there's no memory left for.
static mut SPARE: i32 = 0;

unsafe extern "system" fn thread_ends(errno: *mut c_void) {
    // SAFETY: `_errno` got it from malloc.
    unsafe { memory::free(errno.cast()) }
}

/// While there's only one thread.
pub fn set_up() {
    SLOT.store(FlsAlloc(Some(thread_ends)).wrapping_add(1), Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn _errno() -> *mut i32 {
    // Getting at a slot changes the last error, which isn't ours to lose.
    let last_error = GetLastError();
    let slot = SLOT.load(Relaxed);
    let mut errno = &raw mut SPARE;
    if slot != 0 {
        let mut value = FlsGetValue(slot - 1).cast::<i32>();
        if value.is_null() {
            // SAFETY: the process always has its heap. This isn't `calloc`,
            // which would come back here to say there's no memory.
            value = unsafe { HeapAlloc(GetProcessHeap(), nt::heap::ZERO_MEMORY, 4) }.cast();
            FlsSetValue(slot - 1, value.cast());
        }
        if !value.is_null() {
            errno = value;
        }
    }
    SetLastError(last_error);
    errno
}

pub fn set_errno(error: i32) {
    // SAFETY: it's always somewhere.
    unsafe { *_errno() = error }
}

/// The errno for the last error of Windows'.
pub fn set_from_last_error() {
    set_errno(match GetLastError() {
        2 | 3 | 18 | 53 | 161 | 206 => ENOENT,
        4 => EMFILE,
        5 | 32 => EACCES,
        17 => EXDEV,
        80 | 183 => EEXIST,
        6 => EBADF,
        8 => ENOMEM,
        109 | 232 => EPIPE,
        112 => ENOSPC,
        145 => ENOTEMPTY,
        998 => EFAULT,
        _ => EINVAL,
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn strerror(error: i32) -> *const i8 {
    usize::try_from(error).ok().and_then(|error| MESSAGES.get(error)).unwrap_or(&c"Unknown error").as_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn perror(about: *const i8) {
    // SAFETY: the caller's string, and one of the above.
    unsafe {
        let mut line = Vec::new();
        let message = CStr::from_ptr(strerror(*_errno()));
        if !about.is_null() && *about != 0 {
            line.extend_from_slice(CStr::from_ptr(about).to_bytes());
            line.extend_from_slice(b": ");
        }
        line.extend_from_slice(message.to_bytes());
        line.push(b'\n');
        stream::put(stream::standard(2), &line);
    }
}
