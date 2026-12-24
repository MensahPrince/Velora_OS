// ============================================================
// stream.rs
// FILE: a descriptor with a buffer. So far there are the three standard ones.
//
// The output to the console isn't kept back, nor the error output anywhere.
// Other output is written when 4 KiB have come together, or at the end.
//
// Programs use some of FILE's fields themselves, so it's laid out as
// Microsoft's is.
//
// SAFETY, for all of these: a FILE pointer is one that __iob_func gave, and
// other pointers are as C has them.
// ============================================================

use crate::descriptor;
use crate::errors::{EBADF, EINVAL, set_errno};
use crate::format::{Arguments, format};
use crate::memory::{free, malloc};
use core::arch::naked_asm;
use core::ffi::{CStr, c_char};
use core::ptr::null_mut;

#[repr(C)]
pub struct File {
    /// Where in the buffer the next character is, or goes.
    next: *mut u8,
    /// How many more can be read from it, or written to it.
    count: i32,
    base: *mut u8,
    flags: i32,
    fd: i32,
    /// The buffer of a stream that has none.
    one: i32,
    size: i32,
    temporary_name: *mut u8,
}

const _: () = assert!(size_of::<File>() == 48);

const READ: i32 = 0x01;
const WRITE: i32 = 0x02;
const NO_BUFFER: i32 = 0x04;
/// The buffer is from malloc here, not the program's.
const OWN_BUFFER: i32 = 0x08;
const AT_END: i32 = 0x10;
const FAILED: i32 = 0x20;

const EOF: i32 = -1;
const SIZE: usize = 4096;

/// The first three are the standard ones, and the rest are for fopen.
#[unsafe(no_mangle)]
pub static mut _iob: [File; 20] = {
    const fn file(fd: i32, flags: i32) -> File {
        File { next: null_mut(), count: 0, base: null_mut(), flags, fd, one: 0, size: 0, temporary_name: null_mut() }
    }
    let mut all = [const { file(-1, 0) }; 20];
    all[0] = file(0, READ);
    all[1] = file(1, WRITE);
    all[2] = file(2, WRITE | NO_BUFFER);
    all
};

#[unsafe(no_mangle)]
pub extern "C" fn __iob_func() -> *mut File {
    (&raw mut _iob).cast()
}

pub fn standard(which: usize) -> *mut File {
    // SAFETY: there are 20.
    unsafe { __iob_func().add(which) }
}

impl File {
    fn set_buffer(&mut self, buffer: *mut u8, size: usize, flags: i32) {
        self.base = buffer;
        self.next = buffer;
        self.size = size as i32;
        self.count = 0;
        self.flags = self.flags & !(OWN_BUFFER | NO_BUFFER) | flags;
    }

    /// Give it a buffer, if it's to have one.
    unsafe fn get_buffer(&mut self) {
        let writes = self.flags & WRITE != 0;
        if !self.base.is_null() || writes && (self.flags & NO_BUFFER != 0 || descriptor::_isatty(self.fd) != 0) {
            return;
        }
        let buffer = if self.flags & NO_BUFFER != 0 { null_mut() } else { unsafe { malloc(SIZE) } };
        if !buffer.is_null() {
            self.set_buffer(buffer, SIZE, OWN_BUFFER);
        } else if !writes {
            let one = (&raw mut self.one).cast();
            self.set_buffer(one, 1, NO_BUFFER);
        }
        if writes {
            self.count = self.size;
        }
    }

    /// Write what's in the buffer. False after an error.
    unsafe fn flush(&mut self) -> bool {
        if self.base.is_null() {
            return true;
        }
        let used = self.next as usize - self.base as usize;
        self.next = self.base;
        if self.flags & WRITE == 0 {
            self.count = 0; // what was typed ahead is forgotten, as on Windows
            return true;
        }
        self.count = self.size;
        if used == 0 || descriptor::write(self.fd, unsafe { core::slice::from_raw_parts(self.base, used) }) {
            return true;
        }
        self.flags |= FAILED;
        false
    }

    /// Get more to read. False at the end, or after an error.
    unsafe fn fill(&mut self) -> bool {
        self.count = 0;
        unsafe { self.get_buffer() };
        self.next = self.base;
        let buffer = unsafe { core::slice::from_raw_parts_mut(self.base, self.size as usize) };
        match descriptor::read(self.fd, buffer) {
            Some(count @ 1..) => {
                self.count = count as i32;
                return true;
            }
            Some(0) => self.flags |= AT_END,
            None => self.flags |= FAILED,
        }
        false
    }

    /// What's there to read without asking for more, or None at the end.
    unsafe fn ready(&mut self) -> Option<&[u8]> {
        if self.flags & READ == 0 {
            self.flags |= FAILED;
            set_errno(EBADF);
            return None;
        }
        if self.count <= 0 && !unsafe { self.fill() } {
            return None;
        }
        Some(unsafe { core::slice::from_raw_parts(self.next, self.count as usize) })
    }

    unsafe fn take(&mut self, count: usize) {
        self.next = unsafe { self.next.add(count) };
        self.count -= count as i32;
    }
}

/// Write to a stream. False after an error.
pub unsafe fn put(file: *mut File, mut bytes: &[u8]) -> bool {
    let file = unsafe { &mut *file };
    if file.flags & WRITE == 0 {
        file.flags |= FAILED;
        set_errno(EBADF);
        return false;
    }
    unsafe {
        file.get_buffer();
        if file.base.is_null() {
            let worked = bytes.is_empty() || descriptor::write(file.fd, bytes);
            if !worked {
                file.flags |= FAILED;
            }
            return worked;
        }
        while !bytes.is_empty() {
            if file.count <= 0 && !file.flush() {
                return false;
            }
            let (now, later) = bytes.split_at(bytes.len().min(file.count as usize));
            file.next.copy_from_nonoverlapping(now.as_ptr(), now.len());
            file.take(now.len());
            bytes = later;
        }
    }
    true
}

pub fn flush_all() {
    for which in 0..3 {
        // SAFETY: those are open for as long as the program runs.
        let file = unsafe { &mut *standard(which) };
        if file.flags & WRITE != 0 {
            unsafe { file.flush() };
        }
    }
}

// ------------------------------------------------------------
// Writing
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fflush(file: *mut File) -> i32 {
    if file.is_null() {
        flush_all();
        return 0;
    }
    if unsafe { (*file).flush() } { 0 } else { EOF }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fputc(c: i32, file: *mut File) -> i32 {
    if unsafe { put(file, &[c as u8]) } { c & 0xFF } else { EOF }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn putc(c: i32, file: *mut File) -> i32 {
    unsafe { fputc(c, file) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn putchar(c: i32) -> i32 {
    unsafe { fputc(c, standard(1)) }
}

/// What programs call when `count`, which they lower themselves, runs out.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _flsbuf(c: i32, file: *mut File) -> i32 {
    unsafe {
        (*file).count = 0;
        fputc(c, file)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fputs(text: *const c_char, file: *mut File) -> i32 {
    if unsafe { put(file, CStr::from_ptr(text).to_bytes()) } { 0 } else { EOF }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn puts(text: *const c_char) -> i32 {
    let out = standard(1);
    if unsafe { put(out, CStr::from_ptr(text).to_bytes()) && put(out, b"\n") } { 0 } else { EOF }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fwrite(items: *const u8, size: usize, count: usize, file: *mut File) -> usize {
    let bytes = size.saturating_mul(count);
    if bytes == 0 {
        return 0;
    }
    if unsafe { put(file, core::slice::from_raw_parts(items, bytes)) } { count } else { 0 }
}

// ------------------------------------------------------------
// Reading
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fgetc(file: *mut File) -> i32 {
    unsafe {
        let file = &mut *file;
        let Some(&[c, ..]) = file.ready() else { return EOF };
        file.take(1);
        c as i32
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getc(file: *mut File) -> i32 {
    unsafe { fgetc(file) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getchar() -> i32 {
    unsafe { fgetc(standard(0)) }
}

/// As `_flsbuf`, for reading.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _filbuf(file: *mut File) -> i32 {
    unsafe {
        (*file).count = 0;
        fgetc(file)
    }
}

/// Put a character back, to be read next.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ungetc(c: i32, file: *mut File) -> i32 {
    unsafe {
        let file = &mut *file;
        if c == EOF || file.flags & READ == 0 {
            return EOF;
        }
        file.get_buffer();
        if file.next == file.base {
            // Only if there's nothing it would be put on top of.
            if file.count > 0 || file.size < 1 {
                return EOF;
            }
            file.next = file.next.add(1);
        }
        file.next = file.next.sub(1);
        *file.next = c as u8;
        file.count += 1;
        file.flags &= !AT_END;
        c & 0xFF
    }
}

/// A line, with its LF, or as much as there's room for.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fgets(buffer: *mut u8, size: i32, file: *mut File) -> *mut u8 {
    if size <= 0 {
        return null_mut();
    }
    let (room, mut have) = (size as usize - 1, 0);
    unsafe {
        let file = &mut *file;
        while have < room {
            let Some(ready) = file.ready() else {
                if have == 0 || file.flags & FAILED != 0 {
                    return null_mut();
                }
                break;
            };
            let ready = &ready[..ready.len().min(room - have)];
            let line = ready.iter().position(|&c| c == b'\n').map(|at| at + 1);
            let count = line.unwrap_or(ready.len());
            buffer.add(have).copy_from_nonoverlapping(ready.as_ptr(), count);
            file.take(count);
            have += count;
            if line.is_some() {
                break;
            }
        }
        *buffer.add(have) = 0;
    }
    buffer
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fread(items: *mut u8, size: usize, count: usize, file: *mut File) -> usize {
    let total = size.saturating_mul(count);
    let mut have = 0;
    unsafe {
        let file = &mut *file;
        while have < total {
            let Some(ready) = file.ready() else { break };
            let now = ready.len().min(total - have);
            items.add(have).copy_from_nonoverlapping(ready.as_ptr(), now);
            file.take(now);
            have += now;
        }
    }
    if size == 0 { 0 } else { have / size }
}

// ------------------------------------------------------------
// The stream itself
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn feof(file: *mut File) -> i32 {
    unsafe { (*file).flags & AT_END }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ferror(file: *mut File) -> i32 {
    unsafe { (*file).flags & FAILED }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn clearerr(file: *mut File) {
    unsafe { (*file).flags &= !(AT_END | FAILED) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _fileno(file: *mut File) -> i32 {
    unsafe { (*file).fd }
}

/// Which buffer to use. "By the line" is as good as "when it's full" on
/// Windows.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn setvbuf(file: *mut File, buffer: *mut u8, mode: i32, size: usize) -> i32 {
    const FULL: i32 = 0;
    const LINE: i32 = 0x40;
    if !matches!(mode, FULL | LINE | NO_BUFFER) || mode != NO_BUFFER && !(2..=0x7FFF_FFFF).contains(&size) {
        set_errno(EINVAL);
        return -1;
    }
    unsafe {
        let file = &mut *file;
        file.flush();
        if file.flags & OWN_BUFFER != 0 {
            free(file.base);
        }
        if mode == NO_BUFFER {
            file.set_buffer(null_mut(), 0, NO_BUFFER);
            return 0;
        }
        let own = buffer.is_null();
        let buffer = if own { malloc(size) } else { buffer };
        if buffer.is_null() {
            file.set_buffer(null_mut(), 0, NO_BUFFER);
            return -1;
        }
        file.set_buffer(buffer, size, if own { OWN_BUFFER } else { 0 });
        if file.flags & WRITE != 0 {
            file.count = file.size;
        }
    }
    0
}

// ------------------------------------------------------------
// printf
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vfprintf(file: *mut File, text: *const c_char, arguments: Arguments) -> i32 {
    // In pieces, but not too small ones: each is a call to the kernel if
    // there's no buffer.
    let mut piece = [0; 512];
    let mut used = 0;
    unsafe {
        let count = format(CStr::from_ptr(text).to_bytes(), arguments, &mut |bytes| {
            if used + bytes.len() > piece.len() {
                let worked = put(file, &piece[..used]);
                used = 0;
                if !worked || bytes.len() > piece.len() {
                    return worked && put(file, bytes);
                }
            }
            piece[used..used + bytes.len()].copy_from_slice(bytes);
            used += bytes.len();
            true
        });
        if put(file, &piece[..used]) { count } else { -1 }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vprintf(text: *const c_char, arguments: Arguments) -> i32 {
    unsafe { vfprintf(standard(1), text, arguments) }
}

/// At most `size` characters. If there are more it gives -1, and if there are
/// just as many, or more, there's no NUL: Microsoft's own way. With no buffer
/// at all it tells how long it would be.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _vsnprintf(buffer: *mut u8, size: usize, text: *const c_char, arguments: Arguments) -> i32 {
    if buffer.is_null() && size == 0 {
        return unsafe { _vscprintf(text, arguments) };
    }
    let mut have = 0;
    unsafe {
        let count = format(CStr::from_ptr(text).to_bytes(), arguments, &mut |bytes| {
            let now = bytes.len().min(size - have);
            buffer.add(have).copy_from_nonoverlapping(bytes.as_ptr(), now);
            have += now;
            now == bytes.len()
        });
        if have < size {
            *buffer.add(have) = 0;
        }
        count
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn vsprintf(buffer: *mut u8, text: *const c_char, arguments: Arguments) -> i32 {
    unsafe { _vsnprintf(buffer, usize::MAX / 2, text, arguments) }
}

/// How long it would be.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _vscprintf(text: *const c_char, arguments: Arguments) -> i32 {
    unsafe { format(CStr::from_ptr(text).to_bytes(), arguments, &mut |_| true) }
}

/// Each of these takes any number of arguments, and passes a pointer to them
/// to the one above that takes that. The first four are in registers, with
/// room for them on the stack below the rest: put them there, and they're all
/// in a row. (A number with a fraction is in the ordinary register as well.)
macro_rules! any_number {
    ($($name:ident => $real:ident, $pointer:literal, $first:literal;)*) => {$(
        #[unsafe(no_mangle)]
        #[unsafe(naked)]
        pub unsafe extern "C" fn $name() {
            naked_asm!(
                "mov [rsp + 8], rcx",
                "mov [rsp + 16], rdx",
                "mov [rsp + 24], r8",
                "mov [rsp + 32], r9",
                concat!("lea ", $pointer, ", [rsp + ", $first, "]"),
                "sub rsp, 40",
                "call {}",
                "add rsp, 40",
                "ret",
                sym $real,
            )
        }
    )*};
}

any_number! {
    printf => vprintf, "rdx", "16";
    fprintf => vfprintf, "r8", "24";
    sprintf => vsprintf, "r8", "24";
    _snprintf => _vsnprintf, "r9", "32";
    _scprintf => _vscprintf, "rdx", "16";
}
