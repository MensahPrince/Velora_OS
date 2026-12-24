// ============================================================
// descriptor.rs
// The numbers C has for open files. So far 0, 1 and 2: the standard input,
// output and error output.
//
// On Windows lines end with CR LF, and C has only LF. So for text (which they
// all are unless a program says otherwise) that's changed on the way.
// ============================================================

use crate::errors::{EBADF, EINVAL, set_errno, set_from_last_error};
use crate::kernel32::*;
use core::cell::UnsafeCell;
use core::ptr::null_mut;
use nt::Handle;

const TEXT: i32 = 0x4000;
const BINARY: i32 = 0x8000;
const CTRL_Z: u8 = 0x1A;
const BROKEN_PIPE: u32 = 109;

struct Descriptor {
    handle: Handle,
    text: bool,
    /// The console, or another device.
    device: bool,
    /// Read, but for the next time.
    kept: Option<u8>,
    /// Ctrl+Z ended it.
    ended: bool,
}

struct Global(UnsafeCell<[Descriptor; 3]>);
// SAFETY: a process has one thread. (With more, each needs a lock.)
unsafe impl Sync for Global {}
static DESCRIPTORS: Global = Global(UnsafeCell::new(
    [const { Descriptor { handle: null_mut(), text: true, device: false, kept: None, ended: false } }; 3],
));

fn descriptor(fd: i32) -> Option<&'static mut Descriptor> {
    // SAFETY: one thread, and nothing here calls out while it has one.
    let all = unsafe { &mut *DESCRIPTORS.0.get() };
    let found = usize::try_from(fd).ok().and_then(|fd| all.get_mut(fd));
    if found.is_none() {
        set_errno(EBADF);
    }
    found
}

pub fn set_up() {
    for fd in 0..3 {
        if let Some(descriptor) = descriptor(fd) {
            descriptor.handle = GetStdHandle((-10 - fd) as u32);
            descriptor.device = GetFileType(descriptor.handle) == 2;
        }
    }
}

impl Descriptor {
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
        set_from_last_error();
        None
    }

    fn read_text(&mut self, buffer: &mut [u8]) -> Option<usize> {
        if self.ended {
            return Some(0);
        }
        let mut have = 0;
        if let Some(byte) = self.kept.take() {
            buffer[0] = byte;
            have = 1;
        }
        // A CR that was kept needs what comes after it. Anything else there is
        // enough by itself, and waiting for more would be wrong.
        if have == 0 || buffer[0] == b'\r' && buffer.len() > 1 {
            have += self.fill(&mut buffer[have..])?;
        }
        let mut out = 0;
        let mut at = 0;
        while at < have {
            let byte = buffer[at];
            at += 1;
            if byte == CTRL_Z && !self.device {
                self.ended = true;
                break;
            }
            if byte == b'\r' {
                if at < have {
                    if buffer[at] == b'\n' {
                        continue;
                    }
                } else if out > 0 {
                    self.kept = Some(byte); // whether an LF comes is for the next time
                    break;
                } else {
                    // Nothing else to return, so this has to know now.
                    let mut next = [0];
                    if self.fill(&mut next)? == 1 {
                        if next[0] == b'\n' {
                            buffer[0] = b'\n';
                            return Some(1);
                        }
                        self.kept = Some(next[0]);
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
                set_from_last_error();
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
    let descriptor = descriptor(fd)?;
    if buffer.is_empty() {
        return Some(0);
    }
    if descriptor.text { descriptor.read_text(buffer) } else { descriptor.fill(buffer) }
}

/// Write all of it. False after an error, which is in errno.
pub fn write(fd: i32, bytes: &[u8]) -> bool {
    match descriptor(fd) {
        Some(descriptor) if descriptor.text => descriptor.send_text(bytes),
        Some(descriptor) => descriptor.send(bytes),
        None => false,
    }
}

/// To the error output, whatever state the streams are in.
pub fn say(text: &[u8]) {
    write(2, text);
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
    let before = core::mem::replace(&mut descriptor.text, mode == TEXT);
    if before { TEXT } else { BINARY }
}
