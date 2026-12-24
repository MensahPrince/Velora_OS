// ============================================================
// format.rs
// What printf does: text with % in it, and the values that go there.
// ============================================================

use crate::errors::{EINVAL, set_errno};
use crate::float::Decimal;
use crate::text::wcslen;
use core::ffi::{CStr, c_char};

/// A va_list: the arguments, 8 bytes each whatever they are.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Arguments(*const u64);

impl Arguments {
    /// SAFETY: there has to be one more.
    unsafe fn next(&mut self) -> u64 {
        unsafe {
            let value = *self.0;
            self.0 = self.0.add(1);
            value
        }
    }

    unsafe fn int(&mut self) -> i32 {
        unsafe { self.next() as i32 }
    }
}

/// Where it all goes. It answers false if it can't take any more.
type Sink<'a> = &'a mut dyn FnMut(&[u8]) -> bool;

struct Output<'a> {
    sink: Sink<'a>,
    count: usize,
    failed: bool,
}

impl Output<'_> {
    fn text(&mut self, bytes: &[u8]) {
        self.count += bytes.len();
        self.failed = self.failed || !bytes.is_empty() && !(self.sink)(bytes);
    }

    fn repeat(&mut self, byte: u8, count: i64) {
        let block = [byte; 64];
        let mut left = count.max(0) as usize;
        while left > 0 && !self.failed {
            let now = left.min(block.len());
            self.text(&block[..now]);
            left -= now;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Size {
    Normal,
    Short,
    Long,
    Eight,
}

/// Everything between a % and its letter.
struct Specification {
    left: bool,
    plus: bool,
    space: bool,
    alternate: bool,
    zeros: bool,
    width: i64,
    precision: Option<i64>,
    size: Size,
}

impl Specification {
    /// `length` characters of something, which `write` writes, with what goes
    /// before and after to make up the width. `prefix` is the sign and the
    /// like: zeros go after it, and spaces before.
    fn field(&self, out: &mut Output, prefix: &[u8], length: i64, zeros: bool, write: impl FnOnce(&mut Output)) {
        let missing = self.width - prefix.len() as i64 - length;
        let zeros = zeros && !self.left;
        if !self.left && !zeros {
            out.repeat(b' ', missing);
        }
        out.text(prefix);
        if zeros {
            out.repeat(b'0', missing);
        }
        write(out);
        if self.left {
            out.repeat(b' ', missing);
        }
    }

    fn sign(&self, negative: bool) -> &'static [u8] {
        match (negative, self.plus, self.space) {
            (true, ..) => b"-",
            (_, true, _) => b"+",
            (_, _, true) => b" ",
            _ => b"",
        }
    }

    fn integer(&self, out: &mut Output, letter: u8, value: u64) {
        let (mut prefix, mut value) = (&b""[..], value);
        if matches!(letter, b'd' | b'i') {
            prefix = self.sign((value as i64) < 0);
            value = (value as i64).unsigned_abs();
        }
        let (base, letters) = match letter {
            b'o' => (8, b"0123456789abcdef"),
            b'x' => (16, b"0123456789abcdef"),
            b'X' | b'p' => (16, b"0123456789ABCDEF"),
            _ => (10, b"0123456789abcdef"),
        };
        if self.alternate && value != 0 && base == 16 {
            prefix = if letter == b'x' { b"0x" } else { b"0X" };
        }
        let mut digits = [0; 22]; // 64 bits in base 8
        let mut at = digits.len();
        let mut rest = value;
        while rest > 0 {
            at -= 1;
            digits[at] = letters[(rest % base) as usize];
            rest /= base;
        }
        let digits = &digits[at..];
        let mut length = (digits.len() as i64).max(self.precision.unwrap_or(1));
        if self.alternate && base == 8 && value != 0 && length == digits.len() as i64 {
            length += 1;
        }
        self.field(out, prefix, length, self.zeros && self.precision.is_none(), |out| {
            out.repeat(b'0', length - digits.len() as i64);
            out.text(digits);
        });
    }

    fn string(&self, out: &mut Output, text: &[u8]) {
        self.field(out, b"", text.len() as i64, self.zeros, |out| out.text(text));
    }

    /// UTF-16, which goes out as UTF-8.
    fn wide_string(&self, out: &mut Output, text: &[u16]) {
        self.field(out, b"", text.len() as i64, self.zeros, |out| {
            for c in char::decode_utf16(text.iter().copied()) {
                out.text(c.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut [0; 4]).as_bytes());
            }
        });
    }

    /// e, f and g, and their capitals.
    fn decimal(&self, out: &mut Output, letter: u8, value: f64) {
        let mut number = Decimal::new(value);
        let mut places = self.precision.unwrap_or(6);
        let mut with_exponent = letter.eq_ignore_ascii_case(&b'e');
        match letter.to_ascii_lowercase() {
            b'f' => number.round(number.exponent as i64 + 1 + places),
            b'e' => number.round(places + 1),
            _ => {
                // `places` is how many digits in all, and it's whichever of
                // the two is shorter, with no zeros at the end.
                let digits = places.max(1);
                number.round(digits);
                let exponent = number.exponent as i64;
                with_exponent = exponent < -4 || exponent >= digits;
                let before = if with_exponent { 1 } else { exponent + 1 };
                places = digits - before;
                if !self.alternate {
                    places = places.min(number.significant() - before).max(0);
                }
            }
        }
        // The digit just before the point, counted from the first.
        let (last, whole) = match with_exponent {
            true => (0, 1),
            false => (number.exponent as i64, number.exponent.max(0) as i64 + 1),
        };
        let has_point = places > 0 || self.alternate;
        let length = whole + has_point as i64 + places + if with_exponent { 5 } else { 0 };
        self.field(out, self.sign(value.is_sign_negative()), length, self.zeros, |out| {
            for i in last + 1 - whole..=last {
                out.text(&[number.digit(i)]);
            }
            if has_point {
                out.text(b".");
            }
            // The digits there are, and then zeros for the rest.
            let digits = places.min((number.count as i64 - last - 1).max(0));
            for i in 1..=digits {
                out.text(&[number.digit(last + i)]);
            }
            out.repeat(b'0', places - digits);
            if with_exponent {
                let power = number.exponent.unsigned_abs();
                let digit = |n: u32| b'0' + (n % 10) as u8;
                let sign = if number.exponent < 0 { b'-' } else { b'+' };
                // It's an e or an E, for G too.
                let e = if letter.is_ascii_uppercase() { b'E' } else { b'e' };
                out.text(&[e, sign, digit(power / 100), digit(power / 10), digit(power)]);
            }
        });
    }

    /// a and A: in base 16, times a power of 2.
    fn hexadecimal(&self, out: &mut Output, letter: u8, value: f64) {
        const PLACES: i64 = 13;
        let places = self.precision.unwrap_or(PLACES);
        let bits = value.to_bits();
        let mut number = bits << 12 >> 12;
        let mut power = (bits >> 52 & 0x7FF) as i32 - 1023;
        let special = (power == 1024).then(|| Decimal::new(value));
        if special.is_some() {
            power = 0;
        } else if power == -1023 {
            power = if number == 0 { 0 } else { -1022 };
        } else {
            number |= 1 << 52;
        }
        if places < PLACES {
            // Half of the last place that's kept.
            number += 1 << ((PLACES - places) * 4 - 1);
        }
        let small = letter == b'a';
        let mut prefix = [0; 3];
        let sign = self.sign(value.is_sign_negative());
        prefix[..sign.len()].copy_from_slice(sign);
        prefix[sign.len()..sign.len() + 2].copy_from_slice(if small { b"0x" } else { b"0X" });
        let has_point = places > 0 || self.alternate;
        let mut digits = [0; 4];
        let mut at = digits.len();
        let mut rest = power.unsigned_abs();
        while rest > 0 || at == digits.len() {
            at -= 1;
            digits[at] = b'0' + (rest % 10) as u8;
            rest /= 10;
        }
        let length = 1 + has_point as i64 + places + 2 + (digits.len() - at) as i64;
        self.field(out, &prefix[..sign.len() + 2], length, self.zeros, |out| {
            let digit = |i: i64| match &special {
                Some(special) => special.digit(i),
                None => {
                    let c = b"0123456789ABCDEF"[(number >> ((PLACES - i) * 4) & 15) as usize];
                    if small { c.to_ascii_lowercase() } else { c }
                }
            };
            out.text(&[digit(0)]);
            if has_point {
                out.text(b".");
            }
            for i in 1..=places.min(PLACES) {
                out.text(&[digit(i)]);
            }
            out.repeat(b'0', places - PLACES);
            out.text(&[if small { b'p' } else { b'P' }, if power < 0 { b'-' } else { b'+' }]);
            out.text(&digits[at..]);
        });
    }
}

/// A number in the text itself, as far as it goes.
fn number(text: &[u8], at: &mut usize) -> i64 {
    let mut value = 0i64;
    while let Some(digit @ b'0'..=b'9') = text.get(*at) {
        value = (value * 10 + (digit - b'0') as i64).min(i32::MAX as i64);
        *at += 1;
    }
    value
}

/// Write `text` with `arguments` in it. How many characters that was, or -1
/// if it couldn't all be written.
///
/// SAFETY: the arguments have to be the ones the text asks for.
pub unsafe fn format(text: &[u8], mut arguments: Arguments, sink: Sink) -> i32 {
    let mut out = Output { sink, count: 0, failed: false };
    let mut at = 0;
    while at < text.len() && !out.failed {
        if text[at] != b'%' {
            let end = text[at..].iter().position(|&c| c == b'%').map_or(text.len(), |length| at + length);
            out.text(&text[at..end]);
            at = end;
            continue;
        }
        at += 1;

        let mut spec = Specification {
            left: false,
            plus: false,
            space: false,
            alternate: false,
            zeros: false,
            width: 0,
            precision: None,
            size: Size::Normal,
        };
        while let Some(&flag) = text.get(at) {
            match flag {
                b'-' => spec.left = true,
                b'+' => spec.plus = true,
                b' ' => spec.space = true,
                b'#' => spec.alternate = true,
                b'0' => spec.zeros = true,
                _ => break,
            }
            at += 1;
        }
        if text.get(at) == Some(&b'*') {
            at += 1;
            let width = unsafe { arguments.int() } as i64;
            spec.left |= width < 0;
            spec.width = width.abs();
        } else {
            spec.width = number(text, &mut at);
        }
        if text.get(at) == Some(&b'.') {
            at += 1;
            spec.precision = if text.get(at) == Some(&b'*') {
                at += 1;
                Some(unsafe { arguments.int() } as i64).filter(|&precision| precision >= 0)
            } else {
                Some(number(text, &mut at))
            };
        }
        while let Some(&size) = text.get(at) {
            let rest = &text[at + 1..];
            match size {
                b'h' => spec.size = Size::Short,
                b'l' if rest.first() == Some(&b'l') => {
                    spec.size = Size::Eight;
                    at += 1;
                }
                b'l' | b'w' => spec.size = Size::Long,
                // A long double is a double to Microsoft; F and N are from
                // the days of 16 bits.
                b'L' | b'F' | b'N' => {}
                b'I' if rest.starts_with(b"64") => {
                    spec.size = Size::Eight;
                    at += 2;
                }
                b'I' if rest.starts_with(b"32") => at += 2,
                // The size of a pointer.
                b'I' | b'z' | b't' | b'j' if matches!(rest.first(), Some(b'd' | b'i' | b'o' | b'u' | b'x' | b'X')) => {
                    spec.size = Size::Eight
                }
                _ => break,
            }
            at += 1;
        }

        let Some(&letter) = text.get(at) else { break };
        at += 1;
        // SAFETY: the argument is what the letter says, or that's the caller's
        // mistake.
        unsafe {
            match letter {
                b'd' | b'i' => {
                    let value = arguments.next();
                    let value = match spec.size {
                        Size::Eight => value as i64,
                        Size::Short => value as i16 as i64,
                        _ => value as i32 as i64,
                    };
                    spec.integer(&mut out, letter, value as u64);
                }
                b'u' | b'o' | b'x' | b'X' => {
                    let value = arguments.next();
                    let value = match spec.size {
                        Size::Eight => value,
                        Size::Short => value as u16 as u64,
                        _ => value as u32 as u64,
                    };
                    spec.integer(&mut out, letter, value);
                }
                b'p' => {
                    spec.precision = Some(16);
                    spec.integer(&mut out, letter, arguments.next());
                }
                b'c' | b'C' => {
                    let value = arguments.next();
                    if is_wide(letter, spec.size) {
                        spec.wide_string(&mut out, &[value as u16]);
                    } else {
                        spec.string(&mut out, &[value as u8]);
                    }
                }
                b's' | b'S' => {
                    let value = arguments.next() as *const u8;
                    let most = spec.precision.map_or(usize::MAX, |precision| precision as usize);
                    if value.is_null() {
                        spec.string(&mut out, &b"(null)"[..most.min(6)]);
                    } else if is_wide(letter, spec.size) {
                        let value = value.cast::<u16>();
                        // It needs no NUL if there's a precision.
                        let length = match spec.precision {
                            Some(_) => (0..most).position(|i| *value.add(i) == 0).unwrap_or(most),
                            None => wcslen(value),
                        };
                        spec.wide_string(&mut out, core::slice::from_raw_parts(value, length));
                    } else {
                        let length = match spec.precision {
                            Some(_) => (0..most).position(|i| *value.add(i) == 0).unwrap_or(most),
                            None => CStr::from_ptr(value.cast::<c_char>()).count_bytes(),
                        };
                        spec.string(&mut out, core::slice::from_raw_parts(value, length));
                    }
                }
                b'e' | b'E' | b'f' | b'g' | b'G' => spec.decimal(&mut out, letter, f64::from_bits(arguments.next())),
                b'a' | b'A' => spec.hexadecimal(&mut out, letter, f64::from_bits(arguments.next())),
                // Writes to memory how much there was so far. Windows refuses
                // that now, since it was used to break into programs.
                b'n' => {
                    set_errno(EINVAL);
                    return -1;
                }
                // %% too.
                other => out.text(&[other]),
            }
        }
    }
    if out.failed { -1 } else { i32::try_from(out.count).unwrap_or(-1) }
}

/// Whether a string or character is UTF-16. A capital means the other kind
/// than usual.
fn is_wide(letter: u8, size: Size) -> bool {
    match size {
        Size::Long => true,
        Size::Short => false,
        _ => letter.is_ascii_uppercase(),
    }
}
