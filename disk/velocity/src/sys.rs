//! The few system calls that Rust's own library has no name for. They're in
//! the C library that every program is linked with anyway.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn mmap(address: *mut c_void, length: usize, protection: c_int, flags: c_int, fd: c_int, offset: c_long) -> *mut c_void;
    fn munmap(address: *mut c_void, length: usize) -> c_int;
    fn setsid() -> c_int;
    fn poll(descriptors: *mut Poll, count: c_ulong, milliseconds: c_int) -> c_int;
    fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
    fn sendmsg(socket: c_int, message: *const Message, flags: c_int) -> isize;
    fn statfs(path: *const c_char, answer: *mut [u64; 32]) -> c_int;
    fn inotify_init1(flags: c_int) -> c_int;
    fn inotify_add_watch(watcher: c_int, path: *const c_char, what: c_uint) -> c_int;
    fn access(path: *const c_char, what: c_int) -> c_int;
    fn gethostname(name: *mut c_char, length: usize) -> c_int;
    fn recvmsg(socket: c_int, message: *mut Message, flags: c_int) -> isize;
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

/// A file that has something to read each time that something in one of these
/// directories is written, comes or goes. Those that aren't there don't count.
pub fn watch(directories: &[&Path]) -> io::Result<std::fs::File> {
    const DONT_WAIT: c_int = 0o4000;
    const CLOSE_ON_EXEC: c_int = 0o2000000;
    /// Written and closed, moved away or here, made, deleted.
    const CHANGES: c_uint = 0x8 | 0x40 | 0x80 | 0x100 | 0x200;
    let watcher = unsafe { std::fs::File::from_raw_fd(worked(inotify_init1(DONT_WAIT | CLOSE_ON_EXEC))?) };
    for directory in directories {
        let path = CString::new(directory.as_os_str().as_bytes())?;
        match worked(unsafe { inotify_add_watch(watcher.as_raw_fd(), path.as_ptr(), CHANGES) }) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(watcher)
}

/// How many bytes are free where `path` is, and how many there are.
pub fn space(path: &Path) -> Option<(u64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // (Its kind, the size of a block, how many there are, and how many are
    // free; the whole answer is 120 bytes.)
    let mut answer = [0u64; 32];
    worked(unsafe { statfs(path.as_ptr(), &mut answer) }).ok()?;
    let [_, block, all, free, ..] = answer;
    Some((free.checked_mul(block)?, all.checked_mul(block)?))
}

/// Whether something can be changed there, or why not.
pub fn may_write(path: &Path) -> io::Result<()> {
    const WRITE: c_int = 2;
    may(path, WRITE)
}

pub fn may_read(path: &Path) -> io::Result<()> {
    const READ: c_int = 4;
    may(path, READ)
}

fn may(path: &Path, what: c_int) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    worked(unsafe { access(path.as_ptr(), what) }).map(drop)
}

/// What this PC calls itself.
pub fn host() -> Option<String> {
    let mut name = [0u8; 256];
    worked(unsafe { gethostname(name.as_mut_ptr() as *mut c_char, name.len() - 1) }).ok()?;
    let name = CStr::from_bytes_until_nul(&name).ok()?.to_string_lossy().into_owned();
    (!name.is_empty()).then_some(name)
}

/// How wide a terminal is, in letters.
pub fn columns(terminal: &impl AsRawFd) -> Option<usize> {
    const SIZE: u64 = 0x5413;
    let mut size = [0u16; 4];
    unsafe { ask(terminal, SIZE, &mut size) }.ok()?;
    Some(size[1] as usize)
}

/// Leave the terminal that this was started from.
pub fn new_session() -> io::Result<()> {
    worked(unsafe { setsid() }).map(drop)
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

/// Wait until one of `files` has something to read, or an error to tell of,
/// or can take more, for those with `true`. Which do.
pub fn wait(files: &[(RawFd, bool)], milliseconds: Option<u32>) -> io::Result<Vec<bool>> {
    const READABLE: i16 = 1;
    const WRITABLE: i16 = 4;
    let mut list: Vec<Poll> = files.iter().map(|&(fd, full)| Poll { fd, wanted: if full { READABLE | WRITABLE } else { READABLE }, found: 0 }).collect();
    let milliseconds = milliseconds.map_or(-1, |time| time.min(i32::MAX as u32) as c_int);
    loop {
        match worked(unsafe { poll(list.as_mut_ptr(), list.len() as c_ulong, milliseconds) }) {
            Ok(_) => return Ok(list.iter().map(|entry| entry.found != 0).collect()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// How long to wait for a program that gives or takes something.
const PATIENCE: u32 = 5000;

/// Read all that comes through a pipe, if that's no more than `most`.
pub fn take(file: &mut std::fs::File, most: usize) -> io::Result<Vec<u8>> {
    let mut all = Vec::new();
    let mut bytes = [0; 16384];
    while wait(&[(file.as_raw_fd(), false)], Some(PATIENCE))?[0] {
        match file.read(&mut bytes) {
            Ok(0) => return Ok(all),
            Ok(count) if all.len() + count > most => return Err(io::ErrorKind::FileTooLarge.into()),
            Ok(count) => all.extend_from_slice(&bytes[..count]),
            Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

/// Write `bytes` into a pipe, as long as somebody reads them.
pub fn give(file: &mut std::fs::File, mut bytes: &[u8]) -> io::Result<()> {
    /// What a pipe that can take more takes without waiting.
    const PIECE: usize = 4096;
    while !bytes.is_empty() {
        if !wait(&[(file.as_raw_fd(), true)], Some(PATIENCE))?[0] {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match file.write(&bytes[..bytes.len().min(PIECE)]) {
            Ok(count) => bytes = &bytes[count..],
            Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Memory to share with another program, as a file that has no name.
pub fn shared_memory(name: &CStr, length: usize) -> io::Result<std::fs::File> {
    const CLOSE_ON_EXEC: c_uint = 1;
    let file = unsafe { std::fs::File::from_raw_fd(worked(memfd_create(name.as_ptr(), CLOSE_ON_EXEC))?) };
    file.set_len(length as u64)?;
    Ok(file)
}

#[repr(C)]
struct Piece {
    start: *mut c_void,
    length: usize,
}

/// `struct msghdr`, as musl and glibc both have it on x86-64.
#[repr(C)]
struct Message {
    name: *mut c_void,
    name_length: c_uint,
    pieces: *mut Piece,
    piece_count: usize,
    control: *mut c_void,
    control_length: usize,
    flags: c_int,
}

/// The most descriptors that go with one message.
pub const MOST_FILES: usize = 28;
const HEAD: usize = 16;
/// Aligned as the headers in it have to be.
#[repr(C, align(8))]
struct Control([u8; HEAD + MOST_FILES * 4]);
const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const DONT_WAIT: c_int = 0x40;

/// Send bytes, and files with the first of them. How many bytes went.
pub fn send(socket: &UnixStream, bytes: &[u8], files: &[RawFd]) -> io::Result<usize> {
    const NO_SIGNAL: c_int = 0x4000;
    assert!(files.len() <= MOST_FILES);
    let mut control = Control([0; HEAD + MOST_FILES * 4]);
    let length = HEAD + files.len() * 4;
    control.0[..8].copy_from_slice(&length.to_le_bytes());
    control.0[8..12].copy_from_slice(&SOL_SOCKET.to_le_bytes());
    control.0[12..16].copy_from_slice(&SCM_RIGHTS.to_le_bytes());
    for (to, file) in control.0[HEAD..].chunks_exact_mut(4).zip(files) {
        to.copy_from_slice(&file.to_le_bytes());
    }
    let mut piece = Piece { start: bytes.as_ptr() as *mut c_void, length: bytes.len() };
    let message = Message {
        name: std::ptr::null_mut(),
        name_length: 0,
        pieces: &mut piece,
        piece_count: 1,
        control: if files.is_empty() { std::ptr::null_mut() } else { control.0.as_mut_ptr() as *mut c_void },
        control_length: if files.is_empty() { 0 } else { length.next_multiple_of(8) },
        flags: 0,
    };
    let count = unsafe { sendmsg(socket.as_raw_fd(), &message, DONT_WAIT | NO_SIGNAL) };
    if count < 0 { Err(io::Error::last_os_error()) } else { Ok(count as usize) }
}

/// Receive what's there, and the files that come with it. How many bytes: 0
/// if the other side has gone.
pub fn receive(socket: &UnixStream, bytes: &mut [u8], files: &mut impl Extend<OwnedFd>) -> io::Result<usize> {
    const CLOSE_ON_EXEC: c_int = 0x4000_0000;
    let mut control = Control([0; HEAD + MOST_FILES * 4]);
    let mut piece = Piece { start: bytes.as_mut_ptr() as *mut c_void, length: bytes.len() };
    let mut message = Message {
        name: std::ptr::null_mut(),
        name_length: 0,
        pieces: &mut piece,
        piece_count: 1,
        control: control.0.as_mut_ptr() as *mut c_void,
        control_length: control.0.len(),
        flags: 0,
    };
    let count = unsafe { recvmsg(socket.as_raw_fd(), &mut message, DONT_WAIT | CLOSE_ON_EXEC) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let number = |at: usize| i32::from_le_bytes([control.0[at], control.0[at + 1], control.0[at + 2], control.0[at + 3]]);
    if message.control_length >= HEAD && (number(8), number(12)) == (SOL_SOCKET, SCM_RIGHTS) {
        let end = (number(0) as usize).min(message.control_length);
        files.extend((HEAD..end).step_by(4).filter(|at| at + 4 <= end).map(|at| unsafe { OwnedFd::from_raw_fd(number(at)) }));
    }
    Ok(count as usize)
}
