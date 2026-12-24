// ============================================================
// text.rs
// Strings. (strlen and the mem functions are Rust's own: see build.rs.)
//
// SAFETY, for all of these: what they're given are strings that end in a NUL,
// and room for the result, as C has it.
// ============================================================

use crate::memory::malloc;
use core::ffi::{CStr, c_char};
use core::ptr::null_mut;

/// How two strings compare: the first characters that differ, or that one has
/// ended, among the first `most`.
unsafe fn compare<T: Copy + PartialEq + Default>(a: *const T, b: *const T, most: usize) -> (T, T) {
    for i in 0..most {
        let (x, y) = unsafe { (*a.add(i), *b.add(i)) };
        if x != y || x == T::default() {
            return (x, y);
        }
    }
    (T::default(), T::default())
}

fn order<T: Ord>((a, b): (T, T)) -> i32 {
    a.cmp(&b) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strcmp(a: *const u8, b: *const u8) -> i32 {
    order(unsafe { compare(a, b, usize::MAX) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strncmp(a: *const u8, b: *const u8, most: usize) -> i32 {
    order(unsafe { compare(a, b, most) })
}

/// Capitals count as small letters.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _stricmp(a: *const u8, b: *const u8) -> i32 {
    unsafe { _strnicmp(a, b, usize::MAX) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _strnicmp(a: *const u8, b: *const u8, most: usize) -> i32 {
    for i in 0..most {
        let (x, y) = unsafe { ((*a.add(i)).to_ascii_lowercase(), (*b.add(i)).to_ascii_lowercase()) };
        if x != y || x == 0 {
            return x as i32 - y as i32;
        }
    }
    0
}

unsafe fn copy<T: Copy + PartialEq + Default>(to: *mut T, from: *const T) {
    for i in 0.. {
        unsafe {
            let c = *from.add(i);
            *to.add(i) = c;
            if c == T::default() {
                return;
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strcpy(to: *mut u8, from: *const u8) -> *mut u8 {
    unsafe { copy(to, from) };
    to
}

/// Always `size` characters: cut off with no NUL, or filled up with them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strncpy(to: *mut u8, from: *const u8, size: usize) -> *mut u8 {
    let mut ended = false;
    for i in 0..size {
        unsafe {
            let c = if ended { 0 } else { *from.add(i) };
            ended = c == 0;
            *to.add(i) = c;
        }
    }
    to
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strcat(to: *mut u8, from: *const u8) -> *mut u8 {
    unsafe { copy(to.add(length(to)), from) };
    to
}

unsafe fn length(text: *const u8) -> usize {
    unsafe { CStr::from_ptr(text.cast::<c_char>()).count_bytes() }
}

/// The first `c`, which can be the NUL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strchr(text: *const u8, c: i32) -> *mut u8 {
    unsafe { memchr(text, c, length(text) + 1) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strrchr(text: *const u8, c: i32) -> *mut u8 {
    unsafe {
        let bytes = core::slice::from_raw_parts(text, length(text) + 1);
        bytes.iter().rposition(|&b| b == c as u8).map_or(null_mut(), |at| text.add(at).cast_mut())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memchr(block: *const u8, c: i32, size: usize) -> *mut u8 {
    unsafe {
        // Not as a slice: C lets `size` go past the end if `c` comes first.
        (0..size).find(|&i| *block.add(i) == c as u8).map_or(null_mut(), |at| block.add(at).cast_mut())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strstr(text: *const u8, wanted: *const u8) -> *mut u8 {
    unsafe {
        let size = length(wanted);
        let (whole, wanted) = (length(text), core::slice::from_raw_parts(wanted, size));
        (0..(whole + 1).saturating_sub(size))
            .find(|&at| core::slice::from_raw_parts(text.add(at), size) == wanted)
            .map_or(null_mut(), |at| text.add(at).cast_mut())
    }
}

/// How far `text` goes with only characters that are in `set`, or only ones
/// that aren't.
unsafe fn span(text: *const u8, set: *const u8, inside: bool) -> usize {
    unsafe {
        let set = CStr::from_ptr(set.cast::<c_char>()).to_bytes();
        let bytes = CStr::from_ptr(text.cast::<c_char>()).to_bytes();
        bytes.iter().position(|c| set.contains(c) != inside).unwrap_or(bytes.len())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strspn(text: *const u8, set: *const u8) -> usize {
    unsafe { span(text, set, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strcspn(text: *const u8, set: *const u8) -> usize {
    unsafe { span(text, set, false) }
}

/// The first character that's in `set`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strpbrk(text: *const u8, set: *const u8) -> *mut u8 {
    unsafe {
        let found = text.add(span(text, set, false));
        if *found == 0 { null_mut() } else { found.cast_mut() }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _strdup(text: *const u8) -> *mut u8 {
    unsafe {
        if text.is_null() {
            return null_mut();
        }
        let block = malloc(length(text) + 1);
        if !block.is_null() {
            copy(block, text);
        }
        block
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wcslen(text: *const u16) -> usize {
    let mut length = 0;
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    length
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wcscmp(a: *const u16, b: *const u16) -> i32 {
    order(unsafe { compare(a, b, usize::MAX) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wcscpy(to: *mut u16, from: *const u16) -> *mut u16 {
    unsafe { copy(to, from) };
    to
}

/// The number that a text starts with, or 0. One that's too big becomes the
/// biggest there is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atoi(text: *const u8) -> i32 {
    // SAFETY: the caller's string.
    let text = unsafe { core::slice::from_raw_parts(text, length(text)) };
    let start = text.iter().position(|c| !matches!(c, b' ' | 9..=13)).unwrap_or(text.len());
    let (negative, digits) = match &text[start..] {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    let mut number = 0i32;
    for digit in digits.iter().take_while(|c| c.is_ascii_digit()).map(|c| (c - b'0') as i32) {
        number = number.saturating_mul(10);
        number = if negative { number.saturating_sub(digit) } else { number.saturating_add(digit) };
    }
    number
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn atol(text: *const u8) -> i32 {
    unsafe { atoi(text) }
}
