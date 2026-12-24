// ============================================================
// console.rs
// The console: what's typed, and text on the screen.
//
// Velora's console is a terminal as on Linux, which has UTF-8, ends lines
// with a line feed, and sends 0x7F for Backspace. A Windows program expects
// UTF-16 (from ReadConsoleW), a carriage return and a line feed, and 8. That's
// put right here, for the console only: what comes from a file or a pipe is
// nobody's to change.
// ============================================================

use crate::ntdll::*;
use crate::sync::Lock;
use crate::{Bool, SetLastError, file, worked};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering::Relaxed};
use nt::{Handle, Status, error};

const ENABLE_LINE_INPUT: u32 = 0x2;
const ENABLE_ECHO_INPUT: u32 = 0x4;
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x200;
/// The input settings the kernel has.
const KERNELS: u32 = 0x7;

// What NtVeloraConsole does.
const GET_MODE: u32 = 0;
const SET_MODE: u32 = 1;
const FLUSH: u32 = 2;

const UTF_8: u32 = 65001;

/// The input settings that change nothing here (such as editing with the
/// mouse), or nothing in the kernel. They start as Windows has them.
static OTHER_INPUT_MODE: AtomicU32 = AtomicU32::new(0x1F0);
/// The output settings. None changes anything: control characters and escape
/// sequences always work. They start as Windows has them.
static OUTPUT_MODE: AtomicU32 = AtomicU32::new(0x3);

/// The line feed that didn't fit after its carriage return.
static LINE_FEED_LEFT: AtomicBool = AtomicBool::new(false);
/// The second half of a character that didn't fit, or 0.
static HALF_LEFT: AtomicU16 = AtomicU16::new(0);
/// The first half of a character that's being written in two calls, or 0.
static HALF_WRITTEN: AtomicU16 = AtomicU16::new(0);
/// One text at a time, or they'd be mixed.
static WRITING: Lock = Lock::new();

/// The kernel's settings for `file`, or why it has none: it isn't the
/// console.
fn kernels_mode(file: Handle) -> Result<u32, Status> {
    let mut mode = 0;
    // SAFETY: `mode` is where it says.
    let status = unsafe { NtVeloraConsole(file, GET_MODE, &mut mode) };
    if status.worked() { Ok(mode) } else { Err(status) }
}

/// Whether `file` is for the screen. It's the same terminal as the keyboard.
/// Windows has a handle for each, so this goes by what it was given as.
fn is_screen(file: Handle) -> bool {
    // SAFETY: the kernel made the parameters.
    let parameters = unsafe { &*nt::parameters() };
    file != parameters.standard_input && (file == parameters.standard_output || file == parameters.standard_error)
}

/// The console, to read from.
pub struct Keyboard {
    file: Handle,
    mode: u32,
}

/// None if `file` is something else.
pub fn keyboard(file: Handle) -> Option<Keyboard> {
    let mode = kernels_mode(file).ok()? | OTHER_INPUT_MODE.load(Relaxed);
    Some(Keyboard { file, mode })
}

impl Keyboard {
    fn lines(&self) -> bool {
        self.mode & ENABLE_LINE_INPUT != 0
    }

    /// What's typed, as it comes, except for Backspace.
    unsafe fn read(&self, buffer: *mut u8, length: u32) -> Result<u32, Status> {
        // SAFETY: the caller's buffer, and only what was read into it.
        unsafe {
            let read = file::read(self.file, buffer, length)?;
            if self.mode & (ENABLE_LINE_INPUT | ENABLE_VIRTUAL_TERMINAL_INPUT) == 0 {
                for i in 0..read as usize {
                    if *buffer.add(i) == 0x7F {
                        *buffer.add(i) = 8;
                    }
                }
            }
            Ok(read)
        }
    }

    /// A line, or as much of it as fits (the rest is for the next time), or
    /// single keys.
    pub unsafe fn read_bytes(&self, buffer: *mut u8, length: u32) -> Result<u32, Status> {
        if length == 0 {
            return Ok(0);
        }
        // SAFETY: the kernel checks the buffer for the first `read` bytes. One
        // more is written only if that's within its length.
        unsafe {
            if LINE_FEED_LEFT.swap(false, Relaxed) {
                *buffer = b'\n';
                return Ok(1);
            }
            let read = self.read(buffer, length)?;
            if read == 0 || !self.lines() {
                return Ok(read);
            }
            let last = buffer.add(read as usize - 1);
            if *last != b'\n' {
                return Ok(read);
            }
            *last = b'\r';
            if read == length {
                LINE_FEED_LEFT.store(true, Relaxed);
                return Ok(read);
            }
            *last.add(1) = b'\n';
            Ok(read + 1)
        }
    }

    /// The same as UTF-16. `length` and what's returned count 16-bit units.
    unsafe fn read_units(&self, buffer: *mut u16, length: u32) -> Result<u32, Status> {
        let mut out = Units { buffer, length, count: 0 };
        if length == 0 {
            return Ok(0);
        }
        let half = HALF_LEFT.swap(0, Relaxed);
        if half != 0 {
            out.push(half);
            return Ok(out.count);
        }
        if LINE_FEED_LEFT.swap(false, Relaxed) {
            out.push(b'\n' as u16);
            return Ok(out.count);
        }
        let mut text = Decoder::new();
        loop {
            // A character never has more units than it has bytes, so this
            // reads nothing that then doesn't fit. In the middle of one, just
            // enough to end it.
            let mut bytes = [0; 512];
            let room = if text.needed > 0 { text.needed } else { length - out.count };
            let asked = room.min(bytes.len() as u32);
            // SAFETY: that much fits.
            let read = match unsafe { self.read(bytes.as_mut_ptr(), asked) } {
                Ok(read) => read,
                Err(_) if out.count > 0 => break,
                Err(status) => return Err(status),
            };
            if read == 0 {
                break;
            }
            for &byte in &bytes[..read as usize] {
                match byte {
                    b'\n' if self.lines() => {
                        text.cut_off(&mut out);
                        out.push(b'\r' as u16);
                        if out.count == length {
                            LINE_FEED_LEFT.store(true, Relaxed);
                        } else {
                            out.push(b'\n' as u16);
                        }
                        return Ok(out.count);
                    }
                    _ => text.byte(byte, &mut out),
                }
            }
            // Go on only for the rest of a character, or of a long line.
            if text.needed == 0 && (!self.lines() || read < asked || out.count >= length) {
                break;
            }
        }
        text.cut_off(&mut out);
        Ok(out.count)
    }
}

/// Where UTF-16 goes.
struct Units {
    buffer: *mut u16,
    length: u32,
    count: u32,
}

impl Units {
    fn push(&mut self, unit: u16) {
        if self.count < self.length {
            // SAFETY: within the length the caller gave.
            unsafe { *self.buffer.add(self.count as usize) = unit };
            self.count += 1;
        } else {
            HALF_LEFT.store(unit, Relaxed); // only the second half of a character
        }
    }

    fn push_char(&mut self, c: char) {
        for &mut unit in c.encode_utf16(&mut [0; 2]) {
            self.push(unit);
        }
    }
}

/// UTF-8 as it comes in, a byte at a time. What isn't UTF-8 becomes U+FFFD.
struct Decoder {
    bytes: [u8; 4],
    have: usize,
    /// How many more bytes the character it's in the middle of has.
    needed: u32,
}

impl Decoder {
    fn new() -> Decoder {
        Decoder { bytes: [0; 4], have: 0, needed: 0 }
    }

    fn byte(&mut self, byte: u8, out: &mut Units) {
        if self.needed > 0 && byte & 0xC0 != 0x80 {
            self.cut_off(out);
        }
        if self.needed == 0 {
            self.needed = match byte {
                0..0x80 => return out.push(byte as u16),
                0xC2..0xE0 => 1,
                0xE0..0xF0 => 2,
                0xF0..0xF5 => 3,
                _ => return out.push_char(char::REPLACEMENT_CHARACTER),
            };
            self.bytes[0] = byte;
            self.have = 1;
            return;
        }
        self.bytes[self.have] = byte;
        self.have += 1;
        self.needed -= 1;
        if self.needed == 0 {
            let text = core::str::from_utf8(&self.bytes[..self.have]).ok();
            out.push_char(text.and_then(|text| text.chars().next()).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    }

    /// The character it was in the middle of doesn't go on.
    fn cut_off(&mut self, out: &mut Units) {
        if core::mem::take(&mut self.needed) > 0 {
            out.push_char(char::REPLACEMENT_CHARACTER);
        }
    }
}

// ------------------------------------------------------------
// What programs call
// ------------------------------------------------------------

/// Give back what a read found: how much, in `count`.
unsafe fn finish_read(read: Result<u32, Status>, count: *mut u32) -> Bool {
    if !count.is_null() {
        // SAFETY: the caller's.
        unsafe { *count = read.unwrap_or(0) };
    }
    match read {
        Ok(_) => 1,
        Err(status) => worked(status) as Bool,
    }
}

/// `length` and `count` are in units, not bytes. `control`, for keys that end
/// a read early, isn't there yet and has to be NULL.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ReadConsoleW(
    file: Handle,
    buffer: *mut u16,
    length: u32,
    count: *mut u32,
    control: *mut u8,
) -> Bool {
    if !control.is_null() {
        SetLastError(error::NOT_SUPPORTED);
        return 0;
    }
    // SAFETY: the caller's buffer.
    let read = match keyboard(file) {
        Some(keyboard) => unsafe { keyboard.read_units(buffer, length) },
        None => Err(Status::INVALID_HANDLE),
    };
    unsafe { finish_read(read, count) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn ReadConsoleA(
    file: Handle,
    buffer: *mut u8,
    length: u32,
    count: *mut u32,
    _control: *mut u8,
) -> Bool {
    // SAFETY: the caller's buffer.
    let read = match keyboard(file) {
        Some(keyboard) => unsafe { keyboard.read_bytes(buffer, length) },
        None => Err(Status::INVALID_HANDLE),
    };
    unsafe { finish_read(read, count) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn WriteConsoleW(
    file: Handle,
    buffer: *const u16,
    length: u32,
    written: *mut u32,
    _reserved: *mut u8,
) -> Bool {
    // SAFETY: the caller's.
    WRITING.with(|| unsafe {
        if !written.is_null() {
            *written = 0;
        }
        if let Err(status) = kernels_mode(file) {
            return worked(status) as Bool;
        }
        let first = core::iter::once(HALF_WRITTEN.swap(0, Relaxed)).filter(|&half| half != 0);
        let units = first.chain((0..length as usize).map(|i| *buffer.add(i)));
        let mut bytes = [0; 512];
        let mut used = 0;
        let send = |bytes: &[u8]| crate::file::WriteFile(file, bytes.as_ptr(), bytes.len() as u32, null_mut(), null_mut()) != 0;
        let mut units = units.peekable();
        while let Some(unit) = units.next() {
            let mut c = char::from_u32(unit as u32);
            if (0xD800..0xDC00).contains(&unit) {
                match units.peek() {
                    // The other half may be in the next call.
                    None => {
                        HALF_WRITTEN.store(unit, Relaxed);
                        break;
                    }
                    Some(&next) if (0xDC00..0xE000).contains(&next) => {
                        units.next();
                        c = char::from_u32(0x1_0000 + ((unit as u32 - 0xD800) << 10) + (next as u32 - 0xDC00));
                    }
                    Some(_) => {}
                }
            }
            if used + 4 > bytes.len() {
                if !send(&bytes[..used]) {
                    return 0;
                }
                used = 0;
            }
            used += c.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut bytes[used..]).len();
        }
        if used > 0 && !send(&bytes[..used]) {
            return 0;
        }
        if !written.is_null() {
            *written = length;
        }
        1
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn WriteConsoleA(
    file: Handle,
    buffer: *const u8,
    length: u32,
    written: *mut u32,
    _reserved: *mut u8,
) -> Bool {
    match kernels_mode(file) {
        // SAFETY: the caller's.
        Ok(_) => unsafe { crate::file::WriteFile(file, buffer, length, written, null_mut()) },
        Err(status) => worked(status) as Bool,
    }
}

/// It fails with ERROR_INVALID_HANDLE if it's not the console: how programs
/// find out.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetConsoleMode(file: Handle, mode: *mut u32) -> Bool {
    let kernels = match kernels_mode(file) {
        Ok(kernels) => kernels,
        Err(status) => return worked(status) as Bool,
    };
    let now = if is_screen(file) { OUTPUT_MODE.load(Relaxed) } else { kernels | OTHER_INPUT_MODE.load(Relaxed) };
    // SAFETY: the caller's.
    unsafe { *mode = now };
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn SetConsoleMode(file: Handle, mode: u32) -> Bool {
    if let Err(status) = kernels_mode(file) {
        return worked(status) as Bool;
    }
    if is_screen(file) {
        if mode & !0x1F != 0 {
            SetLastError(error::INVALID_PARAMETER);
            return 0;
        }
        OUTPUT_MODE.store(mode, Relaxed);
        return 1;
    }
    // Only a line can be shown as it's typed.
    if mode & !0x3FF != 0 || mode & (ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT) == ENABLE_ECHO_INPUT {
        SetLastError(error::INVALID_PARAMETER);
        return 0;
    }
    let mut kernels = mode & KERNELS;
    // SAFETY: `kernels` is where it says.
    if !worked(unsafe { NtVeloraConsole(file, SET_MODE, &mut kernels) }) {
        return 0;
    }
    OTHER_INPUT_MODE.store(mode & !KERNELS, Relaxed);
    1
}

/// Forget what's been typed and not read yet.
#[unsafe(no_mangle)]
pub extern "system" fn FlushConsoleInputBuffer(file: Handle) -> Bool {
    LINE_FEED_LEFT.store(false, Relaxed);
    HALF_LEFT.store(0, Relaxed);
    // SAFETY: it has no value.
    worked(unsafe { NtVeloraConsole(file, FLUSH, null_mut()) }) as Bool
}

/// How the bytes ReadFile and WriteFile use stand for characters.
#[unsafe(no_mangle)]
pub extern "system" fn GetConsoleCP() -> u32 {
    UTF_8
}

#[unsafe(no_mangle)]
pub extern "system" fn GetConsoleOutputCP() -> u32 {
    UTF_8
}

/// There's only the one.
#[unsafe(no_mangle)]
pub extern "system" fn SetConsoleCP(page: u32) -> Bool {
    if page != UTF_8 {
        SetLastError(error::INVALID_PARAMETER);
    }
    (page == UTF_8) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn SetConsoleOutputCP(page: u32) -> Bool {
    SetConsoleCP(page)
}
