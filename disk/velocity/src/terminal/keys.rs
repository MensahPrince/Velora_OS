//! What a terminal sends to a program for a key, or for the mouse. Keys are
//! Linux's numbers, on a US keyboard.

use super::{Mouse, Terminal};

/// Bits that say what's held down, as Wayland has them.
pub const SHIFT: u32 = 1;
pub const CAPITALS: u32 = 1 << 1;
pub const CONTROL: u32 = 1 << 2;
pub const ALT: u32 = 1 << 3;

const ROWS: [(u32, &str, &str); 5] = [
    (2, "1234567890-=", "!@#$%^&*()_+"),
    (16, "qwertyuiop[]", "QWERTYUIOP{}"),
    (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
    (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    (57, " ", " "),
];
/// The numbers' block.
const BLOCK: (u32, &str) = (71, "789-456+1230.");
const PAGE_UP: u32 = 104;
const PAGE_DOWN: u32 = 109;

/// The character on a key, if it has one.
pub fn character(code: u32, held: u32) -> Option<char> {
    let find = |first: u32, row: &str| code.checked_sub(first).and_then(|at| row.chars().nth(at as usize));
    let plain = ROWS.iter().find_map(|(first, plain, _)| find(*first, plain));
    let shifted = ROWS.iter().find_map(|(first, _, shifted)| find(*first, shifted));
    // Caps Lock is for letters only.
    let capital = held & CAPITALS != 0 && plain.is_some_and(|character| character.is_ascii_lowercase());
    let found = if (held & SHIFT != 0) != capital { shifted } else { plain };
    found.or_else(|| find(BLOCK.0, BLOCK.1)).or(match code {
        55 => Some('*'),
        98 => Some('/'),
        _ => None,
    })
}

/// How a key looks back through what has scrolled away, in pages, if it does.
pub fn pages(code: u32, held: u32) -> Option<isize> {
    match code {
        PAGE_UP if held & SHIFT != 0 => Some(1),
        PAGE_DOWN if held & SHIFT != 0 => Some(-1),
        _ => None,
    }
}

/// What's done with what's copied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Clipboard {
    Copy,
    Paste,
}

/// Ctrl+Shift+C and V, as Ctrl+C is for the program; or the old ones with
/// Insert.
pub fn clipboard(code: u32, held: u32) -> Option<Clipboard> {
    const C: u32 = 46;
    const V: u32 = 47;
    const INSERT: u32 = 110;
    match (code, held & (SHIFT | CONTROL | ALT)) {
        (C, BOTH) | (INSERT, CONTROL) => Some(Clipboard::Copy),
        (V, BOTH) | (INSERT, SHIFT) => Some(Clipboard::Paste),
        _ => None,
    }
}
const BOTH: u32 = SHIFT | CONTROL;

impl Terminal {
    /// What `code` sends while `held` is held down.
    pub fn key(&self, code: u32, held: u32) -> Vec<u8> {
        const ESCAPE: u8 = 0x1B;
        let before = |bytes: Vec<u8>| if held & ALT != 0 { [vec![ESCAPE], bytes].concat() } else { bytes };
        // xterm's number for them, in the longer sequences.
        let number = 1 + (held & SHIFT) + (held & ALT) / ALT * 2 + (held & CONTROL) / CONTROL * 4;
        let letter = |letter: char| match (number, self.modes.arrows) {
            (1, true) => format!("\x1bO{letter}"),
            (1, false) => format!("\x1b[{letter}"),
            _ => format!("\x1b[1;{number}{letter}"),
        };
        let function = |letter: char| if number == 1 { format!("\x1bO{letter}") } else { format!("\x1b[1;{number}{letter}") };
        let tilde = |which: u32| if number == 1 { format!("\x1b[{which}~") } else { format!("\x1b[{which};{number}~") };
        let text = match code {
            1 => return before(vec![ESCAPE]),
            14 => return before(vec![if held & CONTROL != 0 { 8 } else { 0x7F }]),
            15 if held & SHIFT != 0 => "\x1b[Z".to_string(),
            15 => return before(vec![b'\t']),
            28 | 96 => return before(vec![b'\r']),
            103 => letter('A'),
            108 => letter('B'),
            106 => letter('C'),
            105 => letter('D'),
            102 => letter('H'),
            107 => letter('F'),
            110 => tilde(2),
            111 => tilde(3),
            PAGE_UP => tilde(5),
            PAGE_DOWN => tilde(6),
            59..=62 => function((b'P' + (code - 59) as u8) as char),
            63 => tilde(15),
            64..=68 => tilde([17, 18, 19, 20, 21][code as usize - 64]),
            87 => tilde(23),
            88 => tilde(24),
            _ => {
                let Some(character) = character(code, held) else { return Vec::new() };
                if held & CONTROL == 0 {
                    return before(character.to_string().into_bytes());
                }
                return match character {
                    'a'..='z' | 'A'..='Z' | '[' | '\\' | ']' | '^' | '_' => before(vec![character as u8 & 0x1F]),
                    ' ' | '@' | '2' => before(vec![0]),
                    '/' | '-' => before(vec![0x1F]),
                    '?' => before(vec![0x7F]),
                    _ => before(vec![character as u8]),
                };
            }
        };
        text.into_bytes()
    }

    /// It's in front now, or not any more.
    pub fn front(&self, is: bool) -> &'static [u8] {
        match (self.modes.focus, is) {
            (false, _) => b"",
            (_, true) => b"\x1b[I",
            (_, false) => b"\x1b[O",
        }
    }

    /// What the mouse sends: `button` is 0, 1 or 2 for the left, middle and
    /// right one, 64 and 65 for the wheel up and down, and None for none.
    pub fn mouse(&self, button: Option<u32>, down: bool, moved: bool, (column, row): (usize, usize), held: u32) -> Vec<u8> {
        const NONE: u32 = 3;
        const MOVED: u32 = 32;
        let wanted = match (moved, button) {
            (false, _) => Mouse::Buttons,
            (true, Some(_)) => Mouse::Pulling,
            (true, None) => Mouse::Everything,
        };
        if self.modes.mouse < wanted {
            return Vec::new();
        }
        let (column, row) = (column.min(self.width - 1) + 1, row.min(self.height - 1) + 1);
        let with = (held & SHIFT) * 4 + (held & ALT) + (held & CONTROL) * 4 + moved as u32 * MOVED;
        if self.modes.mouse_numbers {
            let end = if down || moved { 'M' } else { 'm' };
            return format!("\x1b[<{};{column};{row}{end}", button.unwrap_or(NONE) + with).into_bytes();
        }
        // The old way, a byte for each, which can't say which was let go.
        let button = if down || moved { button.unwrap_or(NONE) } else { NONE };
        let byte = |value: usize| (value + 32).min(255) as u8;
        vec![0x1B, b'[', b'M', byte((button + with) as usize), byte(column), byte(row)]
    }

    /// Whether programs hear of the mouse.
    pub fn wants_mouse(&self) -> bool {
        self.modes.mouse != Mouse::Nothing
    }
}
