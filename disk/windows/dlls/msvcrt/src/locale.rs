// ============================================================
// locale.rs
// How the user's language writes numbers and so on. There's only C's own.
// ============================================================

use core::ffi::{CStr, c_char};
use core::ptr::null;

/// struct lconv.
#[repr(C)]
pub struct Conventions {
    /// The decimal point; the thousands separator and grouping; for money the
    /// two currency symbols, the same three again, and the two signs.
    texts: [*const c_char; 10],
    /// How money is set out: CHAR_MAX for "nobody says".
    money: [u8; 8],
    /// The same texts in UTF-16, without the two groupings.
    wide_texts: [*const u16; 8],
}

// SAFETY: it never changes.
unsafe impl Sync for Conventions {}

const NONE: *const c_char = c"".as_ptr();
const WIDE_NONE: *const u16 = &0;
const WIDE_POINT: *const u16 = [b'.' as u16, 0].as_ptr();

static CONVENTIONS: Conventions = Conventions {
    texts: [c".".as_ptr(), NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE],
    money: [127; 8],
    wide_texts: [WIDE_POINT, WIDE_NONE, WIDE_NONE, WIDE_NONE, WIDE_NONE, WIDE_NONE, WIDE_NONE, WIDE_NONE],
};

#[unsafe(no_mangle)]
pub extern "C" fn localeconv() -> *const Conventions {
    &CONVENTIONS
}

/// NULL asks which it is, and "" is for the user's own.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn setlocale(category: i32, name: *const c_char) -> *const c_char {
    // SAFETY: the caller's string.
    let known = name.is_null() || matches!(unsafe { CStr::from_ptr(name) }.to_bytes(), b"" | b"C");
    if known && (0..=5).contains(&category) { c"C".as_ptr() } else { null() }
}

/// The code page: 0 in C's locale, where a character is a byte.
#[unsafe(no_mangle)]
pub extern "C" fn ___lc_codepage_func() -> u32 {
    0
}

/// The most bytes in a character.
#[unsafe(no_mangle)]
pub extern "C" fn ___mb_cur_max_func() -> i32 {
    1
}
