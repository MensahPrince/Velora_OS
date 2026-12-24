// ============================================================
// text.rs
// Text from bytes to UTF-16 and back. Velora's code page is UTF-8, whichever
// of the system's code pages is asked for.
// ============================================================

use crate::{Bool, SetLastError};
use nt::error;

const UTF_8: u32 = 65001;
/// Refuse what can't be turned into the other, instead of a U+FFFD.
const ERROR_IF_INVALID: u32 = 0x8;
const ERROR_IF_INVALID_UNITS: u32 = 0x80;

/// CP_ACP, CP_OEMCP, CP_THREAD_ACP or UTF-8 by its number.
fn known(page: u32) -> bool {
    matches!(page, 0 | 1 | 3 | UTF_8)
}

/// Where the result goes. With a length of 0 it's only counted.
struct Out<T> {
    buffer: *mut T,
    length: usize,
    count: usize,
}

impl<T: Copy> Out<T> {
    fn push(&mut self, items: &[T]) {
        for &item in items {
            if self.count < self.length {
                // SAFETY: within the length the caller gave.
                unsafe { self.buffer.add(self.count).write(item) };
            }
            self.count += 1;
        }
    }

    fn finish(self) -> i32 {
        if self.length > 0 && self.count > self.length {
            SetLastError(error::INSUFFICIENT_BUFFER);
            return 0;
        }
        self.count as i32
    }
}

/// The caller's text: `length` items, or up to and with its NUL if that's -1.
unsafe fn given<'a, T: Copy + Default + PartialEq>(text: *const T, length: i32) -> Option<&'a [T]> {
    if text.is_null() || length == 0 || length < -1 {
        SetLastError(error::INVALID_PARAMETER);
        return None;
    }
    let mut count = length as usize;
    // SAFETY: as long as the caller says, or it ends in a NUL.
    unsafe {
        if length == -1 {
            count = 1;
            while *text.add(count - 1) != T::default() {
                count += 1;
            }
        }
        Some(core::slice::from_raw_parts(text, count))
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn MultiByteToWideChar(
    page: u32,
    flags: u32,
    text: *const u8,
    length: i32,
    buffer: *mut u16,
    room: i32,
) -> i32 {
    if !known(page) || room < 0 {
        SetLastError(error::INVALID_PARAMETER);
        return 0;
    }
    // SAFETY: the caller's.
    let Some(text) = (unsafe { given(text, length) }) else { return 0 };
    let mut out = Out { buffer, length: room as usize, count: 0 };
    for chunk in text.utf8_chunks() {
        for c in chunk.valid().chars() {
            out.push(c.encode_utf16(&mut [0; 2]));
        }
        if !chunk.invalid().is_empty() {
            if flags & ERROR_IF_INVALID != 0 {
                SetLastError(error::NO_UNICODE_TRANSLATION);
                return 0;
            }
            out.push(&[0xFFFD]);
        }
    }
    out.finish()
}

/// `other`, what to put for a character the code page doesn't have, isn't
/// needed: UTF-8 has them all.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn WideCharToMultiByte(
    page: u32,
    flags: u32,
    text: *const u16,
    length: i32,
    buffer: *mut u8,
    room: i32,
    other: *const u8,
    used_other: *mut Bool,
) -> i32 {
    if !known(page) || room < 0 || page == UTF_8 && (!other.is_null() || !used_other.is_null()) {
        SetLastError(error::INVALID_PARAMETER);
        return 0;
    }
    if !used_other.is_null() {
        // SAFETY: the caller's.
        unsafe { *used_other = 0 };
    }
    // SAFETY: the caller's.
    let Some(text) = (unsafe { given(text, length) }) else { return 0 };
    let mut out = Out { buffer, length: room as usize, count: 0 };
    for c in char::decode_utf16(text.iter().copied()) {
        if c.is_err() && flags & ERROR_IF_INVALID_UNITS != 0 {
            SetLastError(error::NO_UNICODE_TRANSLATION);
            return 0;
        }
        out.push(c.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut [0; 4]).as_bytes());
    }
    out.finish()
}

/// Whether a byte is the first of two, in the code pages for Chinese, Japanese
/// and Korean. In UTF-8 none is.
#[unsafe(no_mangle)]
pub extern "system" fn IsDBCSLeadByteEx(_page: u32, _byte: u8) -> Bool {
    0
}

/// The code page of bytes that nobody says anything else of.
#[unsafe(no_mangle)]
pub extern "system" fn GetACP() -> u32 {
    UTF_8
}
