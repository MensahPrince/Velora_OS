// ============================================================
// descriptor.rs
// The numbers C has for open files. 0, 1 and 2 are the standard input,
// output and error output, and `_open` gives others.
//
// On Windows lines end with CR LF, and C has only LF. So for text (which
// files are unless a program says otherwise) that's changed on the way.
// ============================================================

use crate::errors::{EBADF, EINVAL, EMFILE, set_errno, set_from_last_error};
use crate::kernel32::*;
use crate::locks::Locked;
use crate::{start, text};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::c_char;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use nt::Handle;

const TEXT: i32 = 0x4000;
const BINARY: i32 = 0x8000;
const CTRL_Z: u8 = 0x1A;
const BROKEN_PIPE: u32 = 109;
const MOST: usize = 2048;

// What _open is told. (The first two bits are for reading or writing.)
pub const WRITE_ONLY: i32 = 0x1;
pub const READ_WRITE: i32 = 0x2;
pub const APPEND: i32 = 0x8;
pub const TEMPORARY: i32 = 0x40;
pub const NO_INHERIT: i32 = 0x80;
pub const CREATE: i32 = 0x100;
pub const TRUNCATE: i32 = 0x200;
pub const EXCLUSIVE: i32 = 0x400;

/// Something open.
struct Descriptor {
    handle: Handle,
    /// The console, or another device.
    device: bool,
    /// A file, whose position can be changed.
    disk: bool,
    text: AtomicBool,
    /// One thread at a time reads, writes or moves in it.
    reading: Locked<Reading>,
}

/// How far reading it is.
#[derive(Clone, Copy, Default)]
struct Reading {
    /// Read, but for the next time. A file goes back instead.
    kept: Option<u8>,
    /// Ctrl+Z ended it.
    ended: bool,
    /// How many of the file's bytes the last read took.
    taken: usize,
    /// Another thread closed it. Its handle may be something else's by now.
    closed: bool,
}

/// They're shared, so that one thread can close what another still reads.
static DESCRIPTORS: Locked<Vec<Option<Arc<Descriptor>>>> = Locked::new(Vec::new());

fn descriptor(fd: i32) -> Option<Arc<Descriptor>> {
    let fd = usize::try_from(fd).ok();
    let found = fd.and_then(|fd| DESCRIPTORS.with(|all| all.get(fd).cloned().flatten()));
    if found.is_none() {
        set_errno(EBADF);
    }
    found
}

/// Use one, while no other thread does.
fn using<R>(fd: i32, f: impl FnOnce(&Descriptor, &mut Reading) -> Option<R>) -> Option<R> {
    let descriptor = descriptor(fd)?;
    descriptor.reading.with(|reading| {
        if reading.closed {
            set_errno(EBADF);
            return None;
        }
        f(&descriptor, reading)
    })
}

fn describe(handle: Handle, text: bool) -> Descriptor {
    let kind = GetFileType(handle);
    let reading = Locked::new(Reading::default());
    Descriptor { handle, device: kind == 2, disk: kind == 1, text: AtomicBool::new(text), reading }
}

pub fn set_up() {
    let standard = [-10, -11, -12].map(|which| Some(Arc::new(describe(GetStdHandle(which as u32), true))));
    DESCRIPTORS.with(|all| all.extend(standard));
}

/// Put it at number `fd`. What was there before. The standard ones are the
/// process's as well.
fn install(all: &mut Vec<Option<Arc<Descriptor>>>, fd: usize, descriptor: Descriptor) -> Option<Arc<Descriptor>> {
    if all.len() <= fd {
        all.resize(fd + 1, None);
    }
    if fd < 3 {
        SetStdHandle((-10 - fd as i32) as u32, descriptor.handle);
    }
    all[fd].replace(Arc::new(descriptor))
}

/// Give it the lowest number that's free. If there's none, close it.
fn add(descriptor: Descriptor) -> i32 {
    let handle = descriptor.handle;
    let fd = DESCRIPTORS.with(|all| {
        let fd = all.iter().position(Option::is_none).unwrap_or(all.len());
        (fd < MOST).then(|| {
            install(all, fd, descriptor);
            fd as i32
        })
    });
    fd.unwrap_or_else(|| {
        CloseHandle(handle);
        set_errno(EMFILE);
        -1
    })
}

/// Whether a file is text, by the flags, or by what the program has set for
/// all if they don't say.
fn is_text(flags: i32) -> bool {
    // SAFETY: only the program changes it.
    let flags = if flags & (TEXT | BINARY) != 0 { flags } else { unsafe { start::_fmode } };
    flags & BINARY == 0
}

/// Open the file at `path`. `mode` is a new file's.
pub unsafe fn open(path: *const c_char, flags: i32, mode: i32) -> i32 {
    const WRITABLE: i32 = 0x80;
    const READ_ONLY: u32 = 0x1;
    const NORMAL: u32 = 0x80;
    const DELETE_ON_CLOSE: u32 = 0x0400_0000;
    let append = flags & APPEND != 0;
    // Only what appends, for that: then the end is found again each time.
    let writing = if append { 0x104 } else { 0x4000_0000 };
    let access = match flags & 3 {
        0 => 0x8000_0000,
        WRITE_ONLY => writing,
        READ_WRITE => 0x8000_0000 | writing,
        _ => {
            set_errno(EINVAL);
            return -1;
        }
    };
    let creation = match (flags & CREATE != 0, flags & EXCLUSIVE != 0, flags & TRUNCATE != 0) {
        (true, true, _) => 1,      // CREATE_NEW
        (true, false, true) => 2,  // CREATE_ALWAYS
        (true, false, false) => 4, // OPEN_ALWAYS
        (false, _, true) => 5,     // TRUNCATE_EXISTING
        (false, _, false) => 3,    // OPEN_EXISTING
    };
    let mut attributes = if flags & CREATE != 0 && mode & WRITABLE == 0 { READ_ONLY } else { NORMAL };
    if flags & TEMPORARY != 0 {
        attributes |= DELETE_ON_CLOSE;
    }
    let security = Security { length: 24, descriptor: null_mut(), inherit: (flags & NO_INHERIT == 0) as i32 };
    // SAFETY: the caller's path, and the rest is ours.
    let handle = unsafe { CreateFileA(path, access, 3, &security, creation, attributes, null_mut()) };
    if handle as isize == -1 {
        set_from_last_error();
        return -1;
    }
    let descriptor = describe(handle, is_text(flags));
    if append && descriptor.disk {
        descriptor.seek(0, 2);
    }
    add(descriptor)
}

impl Descriptor {
    /// Where that leaves it. None if it has no position.
    fn seek(&self, distance: i64, from: i32) -> Option<i64> {
        let mut position = 0;
        // SAFETY: `position` is where it says.
        if unsafe { SetFilePointerEx(self.handle, distance, &mut position, from as u32) } == 0 {
            set_from_last_error();
            return None;
        }
        Some(position)
    }

    /// Some of what's there, or 0 at the end. None if it can't be read.
    fn fill(&self, buffer: &mut [u8]) -> Option<usize> {
        let mut count = 0;
        let length = buffer.len().min(0x4000_0000) as u32;
        // SAFETY: the buffer is as long as that.
        if unsafe { ReadFile(self.handle, buffer.as_mut_ptr(), length, &mut count, null_mut()) } != 0 {
            return Some(count as usize);
        }
        if GetLastError() == BROKEN_PIPE {
            return Some(0); // everyone who wrote to it is done
        }
        // Not open to be read is a bad descriptor to C, not a lack of rights.
        if GetLastError() == 5 { set_errno(EBADF) } else { set_from_last_error() }
        None
    }

    /// The last byte that was read is for the next time.
    fn put_back(&self, reading: &mut Reading, byte: u8) {
        if self.disk && self.seek(-1, 1).is_some() {
            reading.taken -= 1;
        } else {
            reading.kept = Some(byte);
        }
    }

    fn read_text(&self, reading: &mut Reading, buffer: &mut [u8]) -> Option<usize> {
        reading.taken = 0;
        if reading.ended {
            return Some(0);
        }
        let mut have = 0;
        if let Some(byte) = reading.kept.take() {
            buffer[0] = byte;
            have = 1;
        }
        // A CR that was kept needs what comes after it. Anything else there is
        // enough by itself, and waiting for more would be wrong.
        if have == 0 || buffer[0] == b'\r' && buffer.len() > 1 {
            have += self.fill(&mut buffer[have..])?;
        }
        reading.taken = have;
        let mut out = 0;
        let mut at = 0;
        while at < have {
            let byte = buffer[at];
            at += 1;
            if byte == CTRL_Z && !self.device {
                reading.ended = true;
                break;
            }
            if byte == b'\r' {
                if at < have {
                    if buffer[at] == b'\n' {
                        continue;
                    }
                } else if out > 0 {
                    self.put_back(reading, byte); // whether an LF comes is for the next time
                    break;
                } else {
                    // Nothing else to return, so this has to know now.
                    let mut next = [0];
                    if self.fill(&mut next)? == 1 {
                        reading.taken += 1;
                        if next[0] == b'\n' {
                            buffer[0] = b'\n';
                            return Some(1);
                        }
                        self.put_back(reading, next[0]);
                    }
                }
            }
            buffer[out] = byte;
            out += 1;
        }
        Some(out)
    }

    /// True if all of it was written.
    fn send(&self, bytes: &[u8]) -> bool {
        bytes.chunks(0x4000_0000).all(|chunk| {
            let mut written = 0;
            // SAFETY: the chunk is as long as that.
            let worked = unsafe { WriteFile(self.handle, chunk.as_ptr(), chunk.len() as u32, &mut written, null_mut()) } != 0;
            if !worked {
                if GetLastError() == 5 { set_errno(EBADF) } else { set_from_last_error() }
            }
            worked
        })
    }

    fn send_text(&self, bytes: &[u8]) -> bool {
        let mut lines = [0; 1024];
        let mut used = 0;
        for &byte in bytes {
            if used + 2 > lines.len() {
                if !self.send(&lines[..used]) {
                    return false;
                }
                used = 0;
            }
            if byte == b'\n' {
                lines[used] = b'\r';
                used += 1;
            }
            lines[used] = byte;
            used += 1;
        }
        used == 0 || self.send(&lines[..used])
    }
}

/// How many were read, 0 at the end, or None after an error, which is in errno.
pub fn read(fd: i32, buffer: &mut [u8]) -> Option<usize> {
    using(fd, |descriptor, reading| {
        if buffer.is_empty() {
            return Some(0);
        }
        if descriptor.is_text() { descriptor.read_text(reading, buffer) } else { descriptor.fill(buffer) }
    })
}

/// Write all of it. False after an error, which is in errno.
pub fn write(fd: i32, bytes: &[u8]) -> bool {
    using(fd, |descriptor, _| {
        let worked = if descriptor.is_text() { descriptor.send_text(bytes) } else { descriptor.send(bytes) };
        worked.then_some(())
    })
    .is_some()
}

/// To the error output, whatever state the streams are in.
pub fn say(text: &[u8]) {
    write(2, text);
}

impl Descriptor {
    fn is_text(&self) -> bool {
        self.text.load(Relaxed)
    }

    /// Once whoever uses it is done. It has no number any more.
    fn close(&self) -> bool {
        self.reading.with(|reading| {
            reading.closed = true;
            if CloseHandle(self.handle) == 0 {
                set_from_last_error();
                return false;
            }
            true
        })
    }
}

pub fn close(fd: i32) -> bool {
    let taken = usize::try_from(fd).ok().and_then(|fd| DESCRIPTORS.with(|all| all.get_mut(fd)?.take()));
    match taken {
        Some(descriptor) => descriptor.close(),
        None => {
            set_errno(EBADF);
            false
        }
    }
}

/// Move to somewhere else in the file.
pub fn seek(fd: i32, distance: i64, from: i32) -> Option<i64> {
    using(fd, |descriptor, reading| {
        if !(0..=2).contains(&from) {
            set_errno(EINVAL);
            return None;
        }
        let position = descriptor.seek(distance, from)?;
        reading.ended = false;
        reading.kept = None;
        Some(position)
    })
}

/// Where it is.
pub fn seek_nowhere(fd: i32) -> Option<i64> {
    using(fd, |descriptor, _| descriptor.seek(0, 1))
}

pub fn text_of(fd: i32) -> bool {
    descriptor(fd).is_some_and(|descriptor| descriptor.is_text())
}

/// How many of the file's bytes the first `count` characters of the last read
/// were, and how many it took in all. For text that has to be looked up in
/// the file again: some of the lines may have ended with only an LF.
pub fn bytes_of(fd: i32, count: usize) -> Option<(usize, usize)> {
    using(fd, |descriptor, reading| {
        let taken = reading.taken;
        let after = descriptor.seek(0, 1)?;
        let mut raw = alloc::vec![0; taken];
        descriptor.seek(-(taken as i64), 1)?;
        let mut have = 0;
        while have < taken {
            match descriptor.fill(&mut raw[have..])? {
                0 => break,
                count => have += count,
            }
        }
        descriptor.seek(after, 0)?;
        let mut at = 0;
        for _ in 0..count {
            at += if raw[at.min(have)..have].starts_with(b"\r\n") { 2 } else { 1 };
        }
        Some((at.min(taken), taken))
    })
}

pub fn handle_of(fd: i32) -> Option<Handle> {
    descriptor(fd).map(|descriptor| descriptor.handle)
}

// ------------------------------------------------------------
// The same for programs
// ------------------------------------------------------------

/// `mode` is only there if a file may be made.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _open(path: *const c_char, flags: i32, mode: i32) -> i32 {
    unsafe { open(path, flags, mode) }
}

/// Files are always shared on Velora.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _sopen(path: *const c_char, flags: i32, _sharing: i32, mode: i32) -> i32 {
    unsafe { open(path, flags, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _creat(path: *const c_char, mode: i32) -> i32 {
    unsafe { open(path, CREATE | TRUNCATE | READ_WRITE, mode) }
}

/// UTF-8, for the functions that take that.
pub unsafe fn narrow(text: *const u16) -> Vec<u8> {
    // SAFETY: the caller's string.
    let units = unsafe { core::slice::from_raw_parts(text, text::wcslen(text)) };
    let mut bytes = String::from_utf16_lossy(units).into_bytes();
    bytes.push(0);
    bytes
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _wopen(path: *const u16, flags: i32, mode: i32) -> i32 {
    unsafe { open(narrow(path).as_ptr().cast(), flags, mode) }
}

#[unsafe(no_mangle)]
pub extern "C" fn _close(fd: i32) -> i32 {
    if close(fd) { 0 } else { -1 }
}

/// Another number for the same open file.
fn copy(fd: i32) -> Option<Descriptor> {
    using(fd, |descriptor, reading| {
        let mut handle = null_mut();
        let process = GetCurrentProcess();
        const SAME_ACCESS: u32 = 2;
        // SAFETY: the new handle goes where it says.
        if unsafe { DuplicateHandle(process, descriptor.handle, process, &mut handle, 0, 1, SAME_ACCESS) } == 0 {
            set_from_last_error();
            return None;
        }
        let &Descriptor { device, disk, .. } = descriptor;
        let text = AtomicBool::new(descriptor.is_text());
        Some(Descriptor { handle, device, disk, text, reading: Locked::new(*reading) })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn _dup(fd: i32) -> i32 {
    copy(fd).map_or(-1, add)
}

/// The same, at number `to`, which is closed first if it's open.
#[unsafe(no_mangle)]
pub extern "C" fn _dup2(fd: i32, to: i32) -> i32 {
    if to < 0 || to as usize >= MOST {
        set_errno(EBADF);
        return -1;
    }
    if fd == to {
        return if descriptor(fd).is_some() { 0 } else { -1 };
    }
    let Some(copy) = copy(fd) else { return -1 };
    if let Some(before) = DESCRIPTORS.with(|all| install(all, to as usize, copy)) {
        before.close();
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _read(fd: i32, buffer: *mut u8, length: u32) -> i32 {
    // SAFETY: the caller's buffer.
    let buffer = unsafe { core::slice::from_raw_parts_mut(buffer, length as usize) };
    read(fd, buffer).map_or(-1, |count| count as i32)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _write(fd: i32, buffer: *const u8, length: u32) -> i32 {
    // SAFETY: the caller's buffer.
    let bytes = unsafe { core::slice::from_raw_parts(buffer, length as usize) };
    if write(fd, bytes) { length as i32 } else { -1 }
}

#[unsafe(no_mangle)]
pub extern "C" fn _lseeki64(fd: i32, distance: i64, from: i32) -> i64 {
    seek(fd, distance, from).unwrap_or(-1)
}

/// A position as the 32 bits that many functions have for it.
pub fn short(position: i64) -> i32 {
    i32::try_from(position).unwrap_or_else(|_| {
        set_errno(EINVAL);
        -1
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn _lseek(fd: i32, distance: i32, from: i32) -> i32 {
    short(_lseeki64(fd, distance as i64, from))
}

#[unsafe(no_mangle)]
pub extern "C" fn _telli64(fd: i32) -> i64 {
    _lseeki64(fd, 0, 1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _tell(fd: i32) -> i32 {
    _lseek(fd, 0, 1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _filelengthi64(fd: i32) -> i64 {
    let mut size = 0;
    let Some(handle) = handle_of(fd) else { return -1 };
    // SAFETY: `size` is where it says.
    if unsafe { GetFileSizeEx(handle, &mut size) } == 0 {
        set_from_last_error();
        return -1;
    }
    size
}

#[unsafe(no_mangle)]
pub extern "C" fn _filelength(fd: i32) -> i32 {
    short(_filelengthi64(fd))
}

/// Make the file so long, cutting it off or adding zeros. The position stays.
#[unsafe(no_mangle)]
pub extern "C" fn _chsize(fd: i32, size: i32) -> i32 {
    let worked = using(fd, |descriptor, _| {
        let before = descriptor.seek(0, 1)?;
        descriptor.seek(size as i64, 0)?;
        let worked = SetEndOfFile(descriptor.handle) != 0;
        if !worked {
            set_from_last_error();
        }
        descriptor.seek(before, 0);
        worked.then_some(())
    });
    if worked.is_some() { 0 } else { -1 }
}

#[unsafe(no_mangle)]
pub extern "C" fn _commit(fd: i32) -> i32 {
    let Some(handle) = handle_of(fd) else { return -1 };
    if FlushFileBuffers(handle) == 0 {
        set_errno(EBADF);
        return -1;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn _get_osfhandle(fd: i32) -> isize {
    handle_of(fd).map_or(-1, |handle| handle as isize)
}

#[unsafe(no_mangle)]
pub extern "C" fn _open_osfhandle(handle: Handle, flags: i32) -> i32 {
    if GetFileType(handle) == 0 {
        set_errno(EBADF);
        return -1;
    }
    add(describe(handle, flags & TEXT != 0))
}

#[unsafe(no_mangle)]
pub extern "C" fn _isatty(fd: i32) -> i32 {
    descriptor(fd).map_or(0, |descriptor| if descriptor.device { 0x40 } else { 0 })
}

/// _O_TEXT or _O_BINARY. Which it was, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn _setmode(fd: i32, mode: i32) -> i32 {
    let Some(descriptor) = descriptor(fd) else { return -1 };
    if mode != TEXT && mode != BINARY {
        set_errno(EINVAL);
        return -1;
    }
    let before = descriptor.text.swap(mode == TEXT, Relaxed);
    if before { TEXT } else { BINARY }
}

