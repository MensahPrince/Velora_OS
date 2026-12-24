//! The few system calls that Rust's own library has no name for. They're in
//! the C library that every program is linked with anyway.

use std::ffi::{c_int, c_long, c_ulong, c_void};
use std::io;
use std::os::fd::{AsRawFd, RawFd};

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn mmap(address: *mut c_void, length: usize, protection: c_int, flags: c_int, fd: c_int, offset: c_long) -> *mut c_void;
    fn munmap(address: *mut c_void, length: usize) -> c_int;
    fn poll(descriptors: *mut Poll, count: c_ulong, milliseconds: c_int) -> c_int;
}

fn worked(result: c_int) -> io::Result<c_int> {
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

/// A request whose argument is a number.
pub fn tell(file: &impl AsRawFd, request: u64, value: u64) -> io::Result<()> {
    worked(unsafe { ioctl(file.as_raw_fd(), request, value) }).map(drop)
}

/// A request that fills in a `T`, which has to be of the right size, and good
/// whatever is in it.
///
/// # Safety
/// The request must be one that writes no more than a `T`.
pub unsafe fn ask<T>(file: &impl AsRawFd, request: u64, answer: &mut T) -> io::Result<()> {
    worked(unsafe { ioctl(file.as_raw_fd(), request, answer as *mut T) }).map(drop)
}

/// A file's memory, or a device's, shared with it.
pub struct Mapping {
    start: *mut c_void,
    length: usize,
}

impl Mapping {
    pub fn shared(file: &impl AsRawFd, length: usize) -> io::Result<Mapping> {
        const READ_AND_WRITE: c_int = 3;
        const SHARED: c_int = 1;
        let start = unsafe { mmap(std::ptr::null_mut(), length, READ_AND_WRITE, SHARED, file.as_raw_fd(), 0) };
        if start as isize == -1 { Err(io::Error::last_os_error()) } else { Ok(Mapping { start, length }) }
    }

    pub fn start(&self) -> *mut u8 {
        self.start as *mut u8
    }

    pub fn length(&self) -> usize {
        self.length
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { munmap(self.start, self.length) };
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Poll {
    fd: RawFd,
    wanted: i16,
    found: i16,
}

/// Wait until one of `files` has something to read, or an error to tell of.
/// Which do.
pub fn wait<const N: usize>(files: [RawFd; N], milliseconds: Option<u32>) -> io::Result<[bool; N]> {
    const READABLE: i16 = 1;
    let mut list = files.map(|fd| Poll { fd, wanted: READABLE, found: 0 });
    let milliseconds = milliseconds.map_or(-1, |time| time.min(i32::MAX as u32) as c_int);
    loop {
        match worked(unsafe { poll(list.as_mut_ptr(), N as c_ulong, milliseconds) }) {
            Ok(_) => return Ok(list.map(|entry| entry.found != 0)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
