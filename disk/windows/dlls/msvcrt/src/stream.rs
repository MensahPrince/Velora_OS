// ============================================================
// stream.rs
// FILE: a descriptor with a buffer. There are the three standard ones, and
// those that fopen gives.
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

use crate::descriptor::{self, APPEND, CREATE, EXCLUSIVE, NO_INHERIT, READ_WRITE, TEMPORARY, TRUNCATE, WRITE_ONLY};
use crate::errors::{EBADF, EEXIST, EINVAL, EMFILE, _errno, set_errno};
use crate::format::{Arguments, format};
use crate::kernel32::GetTempPathA;
use crate::locks::{self, Held, Lock, Locked};
use crate::memory::{free, malloc};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::arch::naked_asm;
use core::ffi::{CStr, c_char};
use core::ptr::null_mut;
use core::sync::atomic::AtomicI32;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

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
/// For both. READ or WRITE is there too once the program has done one, and
/// has to seek before it does the other.
const BOTH: i32 = 0x80;
/// It's about to be opened, or closed.
const RESERVED: i32 = 0x10_0000;

const EOF: i32 = -1;
const SIZE: usize = 4096;

const fn file(fd: i32, flags: i32) -> File {
    File { next: null_mut(), count: 0, base: null_mut(), flags, fd, one: 0, size: 0, temporary_name: null_mut() }
}

/// The first three are the standard ones, and the rest are for fopen.
#[unsafe(no_mangle)]
pub static mut _iob: [File; 20] = {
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

/// One that didn't fit in there. A program only gets to see its first part.
#[repr(C)]
struct Extra {
    file: File,
    lock: Lock,
}

/// Those. They stay, to be used again.
static MORE: Locked<Vec<*mut Extra>> = Locked::new(Vec::new());

/// Number `index` of every stream there is, open or not.
fn number(index: usize) -> Option<*mut File> {
    if index < 20 {
        return Some(standard(index));
    }
    MORE.with(|more| more.get(index - 20).map(|extra| extra.cast()))
}

fn all() -> impl Iterator<Item = *mut File> {
    // By number, as the program may open more meanwhile.
    (0..).map_while(number)
}

/// Only one thread at a time uses a stream. This is for as long as it's kept.
unsafe fn hold<'a>(file: *mut File) -> Held<'a> {
    unsafe { lock_of(file) }.hold()
}

unsafe fn lock_of<'a>(file: *mut File) -> &'a Lock {
    let first = __iob_func();
    if (first..first.wrapping_add(20)).contains(&file) {
        // SAFETY: both are within `_iob`.
        return locks::numbered(locks::STREAMS + unsafe { file.offset_from(first) } as usize);
    }
    unsafe { &(*file.cast::<Extra>()).lock }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _lock_file(file: *mut File) {
    unsafe { lock_of(file) }.enter();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _unlock_file(file: *mut File) {
    unsafe { lock_of(file) }.leave();
}

/// A stream's flags, for looking at one that another thread may be using.
unsafe fn flags_of<'a>(file: *mut File) -> &'a AtomicI32 {
    unsafe { AtomicI32::from_ptr(&raw mut (*file).flags) }
}

/// One that wasn't in use. It's the caller's from now on, who opens it or gives
/// it back.
fn reserve() -> *mut File {
    for file in all() {
        // SAFETY: they're all there for good.
        if unsafe { flags_of(file) }.compare_exchange(0, RESERVED, Acquire, Relaxed).is_ok() {
            return file;
        }
    }
    let new = Box::into_raw(Box::new(Extra { file: file(-1, RESERVED), lock: Lock::new() }));
    MORE.with(|more| more.push(new));
    new.cast()
}

/// It isn't in use any more. Nothing here may touch it after this.
unsafe fn release(file: *mut File) {
    unsafe {
        file.write(self::file(-1, RESERVED));
        flags_of(file).store(0, Release);
    }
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

    /// One that's for both is for neither until it's used again.
    fn settle(&mut self) {
        if self.flags & BOTH != 0 {
            self.flags &= !(READ | WRITE);
            self.count = 0;
        }
    }

    /// Get ready to read, or to write. False if it can't be done.
    unsafe fn begin(&mut self, what: i32) -> bool {
        if self.flags & what != 0 {
            return true;
        }
        // At the end of what there is to read, it can go on writing.
        let other = self.flags & (READ | WRITE);
        if self.flags & BOTH == 0 || other == WRITE || other == READ && self.flags & AT_END == 0 {
            self.flags |= FAILED;
            set_errno(EBADF);
            return false;
        }
        self.flags = self.flags & !(READ | WRITE) | what;
        self.next = self.base;
        self.count = if what == WRITE && !self.base.is_null() { self.size } else { 0 };
        true
    }

    /// Where it is in the file, as the program sees it.
    unsafe fn position(&mut self) -> Option<i64> {
        let position = descriptor::seek_nowhere(self.fd)?;
        if self.base.is_null() {
            return Some(position);
        }
        let used = self.next as usize - self.base as usize;
        let text = descriptor::text_of(self.fd);
        if self.flags & WRITE != 0 {
            let waiting = unsafe { core::slice::from_raw_parts(self.base, used) };
            let lines = if text { waiting.iter().filter(|&&c| c == b'\n').count() } else { 0 };
            return Some(position + (used + lines) as i64);
        }
        if self.flags & READ == 0 || self.count <= 0 {
            return Some(position);
        }
        if !text {
            return Some(position - self.count as i64);
        }
        let (before, all) = descriptor::bytes_of(self.fd, used)?;
        Some(position - (all - before) as i64)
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
            self.settle();
            return true;
        }
        self.count = self.size;
        self.settle();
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
        if !unsafe { self.begin(READ) } {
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
    let _held = unsafe { hold(file) };
    let file = unsafe { &mut *file };
    unsafe {
        if !file.begin(WRITE) {
            return false;
        }
        file.get_buffer();
        if file.base.is_null() {
            let worked = bytes.is_empty() || descriptor::write(file.fd, bytes);
            if !worked {
                file.flags |= FAILED;
            }
            return worked;
        }
        while !bytes.is_empty() {
            // One that's for reading too is for neither after that.
            if file.count <= 0 && !(file.flush() && file.begin(WRITE)) {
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

/// Those with something to write, using `lock` for each. One that's read from
/// isn't waited for: that may take until somebody types something.
fn flush_with(lock: impl Fn(&'static Lock) -> Option<Held<'static>>) {
    for file in all() {
        // SAFETY: they're all there for good.
        unsafe {
            if flags_of(file).load(Relaxed) & WRITE != 0
                && let Some(_held) = lock(lock_of(file))
                && (*file).flags & WRITE != 0
            {
                (*file).flush();
            }
        }
    }
}

pub fn flush_all() {
    flush_with(|lock| Some(lock.hold()));
}

/// The same with the other threads gone: what one was in the middle of writing
/// is lost, and mustn't be waited for.
pub fn flush_what_can_be() {
    flush_with(Lock::try_hold);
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
    let _held = unsafe { hold(file) };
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
        let _held = hold(file);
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
    let _held = unsafe { hold(out) };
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
        let _held = hold(file);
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
        let _held = hold(file);
        (*file).count = 0;
        fgetc(file)
    }
}

/// Put a character back, to be read next.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ungetc(c: i32, file: *mut File) -> i32 {
    unsafe {
        let _held = hold(file);
        let file = &mut *file;
        if c == EOF || !file.begin(READ) {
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
        let _held = hold(file);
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
        let _held = hold(file);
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
// Opening and closing
// ------------------------------------------------------------

/// What `r`, `w+b` and the like mean: the stream's flags, and _open's.
fn mode_of(mode: &[u8]) -> Option<(i32, i32)> {
    let (mut stream, mut open) = match mode.first()? {
        b'r' => (READ, 0),
        b'w' => (WRITE, WRITE_ONLY | CREATE | TRUNCATE),
        b'a' => (WRITE, WRITE_ONLY | CREATE | APPEND),
        _ => return None,
    };
    for letter in &mode[1..] {
        match letter {
            b'+' => {
                stream = BOTH;
                open = open & !WRITE_ONLY | READ_WRITE;
            }
            b'b' => open |= 0x8000,
            b't' => open |= 0x4000,
            b'x' => open |= EXCLUSIVE,
            b'D' => open |= TEMPORARY,
            b'N' => open |= NO_INHERIT,
            b',' => break, // an encoding: everything is UTF-8 here
            _ => {}        // about speed, or nothing
        }
    }
    Some((stream, open))
}

/// `file` is reserved. If it can't be opened, it's given back.
unsafe fn open_as(file: *mut File, path: *const c_char, mode: *const c_char) -> *mut File {
    unsafe {
        let Some((flags, open)) = mode_of(CStr::from_ptr(mode).to_bytes()) else {
            release(file);
            set_errno(EINVAL);
            return null_mut();
        };
        let fd = descriptor::open(path, open, 0o600);
        if fd < 0 {
            release(file);
            return null_mut();
        }
        file.write(self::file(fd, flags));
    }
    file
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fopen(path: *const c_char, mode: *const c_char) -> *mut File {
    unsafe { open_as(reserve(), path, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _wfopen(path: *const u16, mode: *const u16) -> *mut File {
    unsafe { fopen(descriptor::narrow(path).as_ptr().cast(), descriptor::narrow(mode).as_ptr().cast()) }
}

/// Close what `file` is, and open another there.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn freopen(path: *const c_char, mode: *const c_char, file: *mut File) -> *mut File {
    unsafe {
        let _held = hold(file);
        close(file);
        open_as(file, path, mode)
    }
}

/// A stream for a descriptor that's open already.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _fdopen(fd: i32, mode: *const c_char) -> *mut File {
    let Some((flags, open)) = mode_of(unsafe { CStr::from_ptr(mode) }.to_bytes()) else {
        set_errno(EINVAL);
        return null_mut();
    };
    if descriptor::handle_of(fd).is_none() {
        return null_mut();
    }
    if open & 0xC000 != 0 {
        descriptor::_setmode(fd, open & 0xC000);
    }
    let file = reserve();
    unsafe { file.write(self::file(fd, flags)) };
    file
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fclose(file: *mut File) -> i32 {
    unsafe {
        let _held = hold(file);
        let result = close(file);
        if (*file).flags == RESERVED {
            release(file);
        }
        result
    }
}

/// Close it, but keep it reserved. The caller has its lock.
unsafe fn close(file: *mut File) -> i32 {
    unsafe {
        let stream = &mut *file;
        if stream.flags & (READ | WRITE | BOTH) == 0 {
            set_errno(EBADF);
            return EOF;
        }
        let written = stream.flush();
        if stream.flags & OWN_BUFFER != 0 {
            free(stream.base);
        }
        let closed = descriptor::close(stream.fd);
        file.write(self::file(-1, RESERVED));
        if written && closed { 0 } else { EOF }
    }
}

/// A new file that nobody else can find, and that's gone when it's closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tmpfile() -> *mut File {
    let mut directory = [0; 512];
    // SAFETY: the buffer is as long as that.
    if unsafe { GetTempPathA(directory.len() as u32, directory.as_mut_ptr()) } as usize >= directory.len() {
        set_errno(EINVAL);
        return null_mut();
    }
    let directory = unsafe { CStr::from_ptr(directory.as_ptr()) }.to_string_lossy();
    for number in 0..10_000 {
        let path = alloc::format!("{directory}t{number}.tmp\0");
        let flags = CREATE | EXCLUSIVE | TEMPORARY | READ_WRITE | 0x8000;
        // SAFETY: the path ends in a NUL.
        unsafe {
            let fd = descriptor::open(path.as_ptr().cast(), flags, 0o600);
            if fd >= 0 {
                let file = reserve();
                file.write(self::file(fd, BOTH));
                return file;
            }
            if *_errno() != EEXIST {
                return null_mut();
            }
        }
    }
    set_errno(EMFILE);
    null_mut()
}

// ------------------------------------------------------------
// Where it is in the file
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _fseeki64(file: *mut File, mut distance: i64, mut from: i32) -> i32 {
    unsafe {
        let _held = hold(file);
        let file = &mut *file;
        if !(0..=2).contains(&from) {
            set_errno(EINVAL);
            return -1;
        }
        if from == 1 {
            let Some(here) = file.position() else { return -1 };
            (distance, from) = (here.saturating_add(distance), 0);
        }
        let written = file.flush();
        file.flags &= !AT_END;
        if written && descriptor::seek(file.fd, distance, from).is_some() { 0 } else { -1 }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fseek(file: *mut File, distance: i32, from: i32) -> i32 {
    unsafe { _fseeki64(file, distance as i64, from) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _ftelli64(file: *mut File) -> i64 {
    unsafe {
        let _held = hold(file);
        (*file).position().unwrap_or(-1)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ftell(file: *mut File) -> i32 {
    descriptor::short(unsafe { _ftelli64(file) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rewind(file: *mut File) {
    unsafe {
        let _held = hold(file);
        _fseeki64(file, 0, 0);
        clearerr(file);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fgetpos(file: *mut File, position: *mut i64) -> i32 {
    unsafe {
        *position = _ftelli64(file);
        if *position < 0 { -1 } else { 0 }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fsetpos(file: *mut File, position: *const i64) -> i32 {
    unsafe { _fseeki64(file, *position, 0) }
}

// ------------------------------------------------------------
// The stream itself
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setbuf(file: *mut File, buffer: *mut u8) {
    const SIZE: usize = 512; // BUFSIZ
    unsafe { setvbuf(file, buffer, if buffer.is_null() { NO_BUFFER } else { 0 }, SIZE) };
}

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
    unsafe {
        let _held = hold(file);
        (*file).flags &= !(AT_END | FAILED);
    }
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
        let _held = hold(file);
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
        let _held = hold(file);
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
