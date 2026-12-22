// ============================================================
// vga_buffer.rs
// This module handles all screen output for Velora_OS.
// It talks directly to VGA hardware at memory address 0xb8000.
// ============================================================

// Volatile ensures the compiler never skips our writes to VGA memory.
// Without this, the compiler might see "nothing reads this" and delete our writes.
use volatile::Volatile;

// fmt gives us Rust's formatting system (the thing that powers println!)
use core::fmt;

// Mutex is a lock. Only one thing can write to the screen at a time.
// spin::Mutex is a special version that works without an OS — it just
// keeps trying ("spinning") until the lock is free.
use spin::Mutex;

// lazy_static lets us create a global variable that initializes at runtime
// instead of compile time. We need this because our Writer contains a
// raw pointer (0xb8000) which Rust can't set up at compile time.
use lazy_static::lazy_static;

// ------------------------------------------------------------------
// COLOR SYSTEM
// ------------------------------------------------------------------

// #[allow(dead_code)] — Rust warns you if you define something and never use it.
// We define all 16 colors but might not use all of them, so we silence the warning.
#[allow(dead_code)]
// #[derive(...)] — Rust auto-generates these abilities for our Color type:
//   Debug     → lets us print it with {:?} for debugging
//   Clone     → lets us make a copy with .clone()
//   Copy      → lets Rust copy it automatically (since it's just a number)
//   PartialEq → lets us compare with ==
//   Eq        → stronger version of PartialEq
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// #[repr(u8)] — store each Color variant as a u8 (1 byte).
// This matters because VGA hardware expects colors as numbers 0-15.
// Without this, Rust might store the enum differently.
#[repr(u8)]
pub enum Color {
    Black = 0,
    Blue = 1,
    Green = 2,
    Cyan = 3,
    Red = 4,
    Magenta = 5,
    Brown = 6,
    LightGray = 7,
    DarkGray = 8,
    LightBlue = 9,
    LightGreen = 10,
    LightCyan = 11,
    LightRed = 12,
    Pink = 13,
    Yellow = 14,
    White = 15,
}

// ColorCode holds the full color byte — both foreground and background packed together.
// Remember: the color byte is 8 bits:
//   bits 0-3 → foreground color (4 bits = 16 colors)
//   bits 4-6 → background color (3 bits = 8 colors)
//   bit  7   → blink
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// #[repr(transparent)] — makes ColorCode have the exact same memory layout as u8.
// This means ColorCode(5u8) takes up exactly 1 byte, just like a raw u8 would.
// We need this so ScreenChar's two fields sit perfectly side by side in memory.
#[repr(transparent)]
struct ColorCode(u8);

impl ColorCode {
    fn new(foreground: Color, background: Color) -> ColorCode {
        // We need to pack both colors into one byte.
        // background goes in the upper 4 bits, foreground in the lower 4 bits.
        //
        // Example: foreground = Red (4 = 0100), background = Black (0 = 0000)
        //
        // Step 1: shift background left by 4 bits
        //   0000 → becomes → 0000 0000 (no change since black is 0)
        //
        // Step 2: OR it with foreground
        //   0000 0000
        // | 0000 0100  (Red = 4)
        // = 0000 0100  → final color byte
        //
        // Another example: foreground = White (15 = 1111), background = Blue (1 = 0001)
        //   background << 4 = 0001 0000
        //   foreground      = 0000 1111
        //   OR result       = 0001 1111  → blue background, white text
        ColorCode((background as u8) << 4 | (foreground as u8))
    }
}

// ------------------------------------------------------------------
// SCREEN CHARACTER — one cell on the screen
// ------------------------------------------------------------------

// ScreenChar represents a single character cell on screen.
// Each cell is exactly 2 bytes:
//   byte 1 → the character (ASCII)
//   byte 2 → the color code (foreground + background + blink)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// #[repr(C)] — lay out fields in the exact order written, like C does.
// Without this, Rust might reorder the fields for optimization,
// which would break things because VGA hardware expects char first, color second.
#[repr(C)]
struct ScreenChar {
    ascii_character: u8,   // the character to display
    color_code: ColorCode, // its color
}

// ------------------------------------------------------------------
// THE BUFFER — the full screen (25 rows × 80 columns)
// ------------------------------------------------------------------

// These constants define screen dimensions.
// VGA text mode is always 25 rows tall and 80 columns wide.
const BUFFER_HEIGHT: usize = 25;
const BUFFER_WIDTH: usize = 80;

// Buffer represents the actual VGA memory at 0xb8000.
// It's a 2D array of ScreenChars — one per screen cell.
// Volatile<ScreenChar> wraps each cell so the compiler never optimizes away our writes.
#[repr(transparent)] // same memory layout as its single field (the 2D array)
struct Buffer {
    chars: [[Volatile<ScreenChar>; BUFFER_WIDTH]; BUFFER_HEIGHT],
}

// ------------------------------------------------------------------
// THE WRITER — our "marker" that writes to the screen
// ------------------------------------------------------------------

// Writer keeps track of where we are on screen and handles all writing.
// Think of it as a person holding a marker at a specific position on the whiteboard.
pub struct Writer {
    column_position: usize, // the cursor's column (0-79; 80 means "wrap before the next character")
    row: usize,             // the cursor's row (0-24)
    color_code: ColorCode,  // colours set by ESC [ ... m, before reverse video
    reverse: bool,          // ESC [ 7 m: foreground and background swapped
    buffer: &'static mut Buffer, // the whiteboard we're writing on (lives at 0xb8000)
    escape: EscapeState,    // how far into an escape sequence we are (see below)
    csi: CsiParams,         // the parameters of that sequence so far
    bold: bool,             // ESC [ 1 m is on: colours 30-37 show as their bright versions
    cursor_enabled: bool,   // whether the hardware cursor's shape has been set up yet
    cursor_visible: bool,   // ESC [ ? 25 l hides it, ESC [ ? 25 h shows it
    saved: SavedCursor,     // ESC 7 / ESC [ s, restored by ESC 8 / ESC [ u
    scroll_top: usize,      // the scrolling region (ESC [ top ; bottom r):
    scroll_bottom: usize,   //   line feeds at its bottom scroll only these rows
    report: [u8; REPORT_SIZE], // replies the terminal owes the program (ESC [ 6 n, ESC [ c),
    report_len: usize,         //   in order, collected by take_report()
    utf8: Utf8,             // a character whose UTF-8 bytes are still arriving
    charsets: Charsets,     // letters, or the pieces lines are drawn with
    newline_returns: bool,  // whether a newline goes back to column 0 as well as down
}

/// The two character sets a program can have at hand, G0 and G1, and which
/// is in use. Each is ASCII or DEC's line drawing, whose letters show as
/// corners and lines: how programs draw boxes without UTF-8.
#[derive(Debug, Clone, Copy)]
struct Charsets {
    drawing: [bool; 2], // whether G0 (ESC ( 0) and G1 (ESC ) 0) are line drawing
    current: usize,     // 0, or 1 after SO; SI goes back
}

impl Charsets {
    /// G1 starts as line drawing, as on the Linux console.
    const START: Charsets = Charsets { drawing: [false, true], current: 0 };
}

/// DEC's line drawing set: what 0x60 to 0x7E show as.
const DEC_DRAWING: [char; 31] = [
    '♦', '▒', '\u{2409}', '\u{240C}', '\u{240D}', '\u{240A}', '°', '±', '\u{2424}', '\u{240B}', '┘', '┐', '┌', '└', '┼', '⎺',
    '⎻', '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
];

/// A UTF-8 decoder's state between bytes, so a character split across two
/// writes still comes out whole.
#[derive(Debug, Clone, Copy)]
struct Utf8 {
    code: u32,  // the bits so far
    needed: u8, // continuation bytes still to come
    min: u32,   // the smallest code point this many bytes may hold (less is overlong)
}

impl Utf8 {
    const EMPTY: Utf8 = Utf8 { code: 0, needed: 0, min: 0 };
}

#[derive(Debug, Clone, Copy)]
struct SavedCursor {
    row: usize,
    column: usize,
    color_code: ColorCode,
    bold: bool,
    reverse: bool,
    charsets: Charsets,
}

// The writer understands the escape sequences that full-screen programs
// (vi, less, top, Neovim) and line editors use, as the Linux console does
// (console_codes(4)), which is why programs are told TERM=linux: cursor
// movement and positioning, erasing, inserting and deleting characters
// and lines, scrolling regions, colours (8 and 16, and 256-colour and
// 24-bit ones brought down to those) and reverse video, saving the
// cursor, and reporting its position. As on Linux, anything else is
// swallowed whole rather than printed: a CSI sequence with a byte it
// can't have, and the string sequences (OSC, DCS, APC, PM: ESC ], P, _,
// ^), which run until BEL or ESC \. Control characters inside a sequence
// still do what they do (a line feed moves down), and ESC starts over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscapeState {
    Ground,             // not in a sequence: bytes are ordinary output
    Escape,             // just saw ESC (0x1B)
    CsiStart,           // just saw ESC [: a ? > = < may follow, marking a private sequence
    Csi,                // inside ESC [ ..., collecting parameters into `csi`
    CsiIgnore,          // a CSI sequence that can't be valid: swallowed up to its final byte
    FunctionKey,        // ESC [ [: one more byte to swallow
    Charset(usize),     // ESC ( or ESC ): one more byte says what G0 or G1 is
    Skip,               // ESC % or ESC #: one more byte to swallow
    Osc,                // just saw ESC ]: P (a palette entry), R (reset), or a number
    Palette(u8),        // ESC ] P: seven hex digits, this many seen
    String,             // an OSC, DCS, APC or PM string: swallowed up to BEL or ESC
}

/// What came right after ESC [: nothing (an ordinary sequence), ? (a DEC
/// private mode), or > = < (other private sequences, which Linux ignores).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Private {
    No,
    Dec,
    Other,
}

/// Room for the replies one write can ask for (a cursor report is at most
/// 10 bytes).
pub const REPORT_SIZE: usize = 64;

/// How many parameters a CSI sequence keeps, as Linux's NPAR; more just
/// overwrite the last.
const CSI_PARAMS: usize = 16;

#[derive(Debug, Clone, Copy)]
struct CsiParams {
    values: [u16; CSI_PARAMS],
    count: usize, // how many have been started (the last may still be growing)
    private: Private,
    /// Inside a 38, 48 or 58 (a colour) followed by ':': its parts may be
    /// separated by ':' as well as ';' (ITU-T T.416).
    colour_parts: bool,
}

impl CsiParams {
    const EMPTY: CsiParams = CsiParams { values: [0; CSI_PARAMS], count: 0, private: Private::No, colour_parts: false };

    /// The parameter being collected: 0 if none has started.
    fn current(&self) -> u16 {
        if self.count == 0 { 0 } else { self.values[self.count - 1] }
    }

    /// ';' (or a ':' within a colour): on to the next parameter.
    fn next(&mut self) {
        if self.count == 0 {
            self.count = 1; // a leading ';' means an empty first parameter
        }
        if self.count < self.values.len() {
            self.count += 1;
        }
    }

    fn params(&self) -> &[u16] {
        &self.values[..self.count]
    }

    fn first(&self) -> usize {
        self.params().first().copied().unwrap_or(0) as usize
    }

    /// Parameter `i`, with a missing or 0 value meaning `default`.
    fn get(&self, i: usize, default: usize) -> usize {
        match self.params().get(i) {
            Some(&v) if v != 0 => v as usize,
            _ => default,
        }
    }
}

const ANSI_TO_VGA: [u8; 8] = [0, 4, 2, 6, 1, 5, 3, 7];
const DEFAULT_FOREGROUND: u8 = Color::Yellow as u8;
const DEFAULT_BACKGROUND: u8 = Color::Black as u8;

impl Writer {
    /// One byte of a program's output, which is UTF-8: a character is
    /// shown once all its bytes are in. A byte that can't be part of one,
    /// or a sequence cut short, shows as U+FFFD.
    pub fn write_utf8_byte(&mut self, byte: u8) {
        if self.utf8.needed > 0 {
            if byte & 0xC0 == 0x80 {
                self.utf8.code = (self.utf8.code << 6) | (byte & 0x3F) as u32;
                self.utf8.needed -= 1;
                if self.utf8.needed == 0 {
                    let Utf8 { code, min, .. } = self.utf8;
                    self.utf8 = Utf8::EMPTY;
                    let decoded = if code >= min { char::from_u32(code) } else { None };
                    self.write_char(decoded.unwrap_or('\u{FFFD}'));
                }
                return;
            }
            // Cut short: the replacement, then this byte afresh.
            self.utf8 = Utf8::EMPTY;
            self.write_char('\u{FFFD}');
        }
        match byte {
            0x00..=0x7F => self.write_byte(byte),
            0xC2..=0xDF => self.utf8 = Utf8 { code: (byte & 0x1F) as u32, needed: 1, min: 0x80 },
            0xE0..=0xEF => self.utf8 = Utf8 { code: (byte & 0x0F) as u32, needed: 2, min: 0x800 },
            0xF0..=0xF4 => self.utf8 = Utf8 { code: (byte & 0x07) as u32, needed: 3, min: 0x1_0000 },
            _ => self.write_char('\u{FFFD}'), // a stray continuation byte, or never valid
        }
    }

    /// One character: ASCII as itself (controls and sequences included);
    /// anything else as its glyph in the VGA font, code page 437, or the
    /// square if it has none, as Linux's console font map does
    /// (`cp437_glyph`). Inside a string sequence it's swallowed; inside
    /// any other, it ends the sequence.
    pub fn write_char(&mut self, c: char) {
        if c.is_ascii() {
            self.write_byte(c as u8);
        } else if self.escape == EscapeState::Ground {
            self.put_glyph(cp437_glyph(c));
        } else if self.escape != EscapeState::String {
            self.escape = EscapeState::Ground;
        }
    }

    /// One ASCII byte: a control character, part of an escape sequence,
    /// or a character to show.
    pub fn write_byte(&mut self, byte: u8) {
        if byte < 0x20 || byte == 0x7F {
            self.control(byte);
            return;
        }
        match self.escape {
            EscapeState::Ground => {
                let drawing = self.charsets.drawing[self.charsets.current];
                self.put_glyph(match byte {
                    b'_' if drawing => b' ',
                    0x60..=0x7E if drawing => cp437_glyph(DEC_DRAWING[byte as usize - 0x60]),
                    _ => byte,
                });
            }
            EscapeState::Escape => {
                self.escape = EscapeState::Ground;
                match byte {
                    b'[' => {
                        self.csi = CsiParams::EMPTY;
                        self.escape = EscapeState::CsiStart;
                    }
                    b']' => self.escape = EscapeState::Osc,
                    b'P' | b'_' | b'^' => self.escape = EscapeState::String,
                    b'(' => self.escape = EscapeState::Charset(0),
                    b')' => self.escape = EscapeState::Charset(1),
                    b'%' | b'#' => self.escape = EscapeState::Skip,
                    b'7' => self.save_cursor(),
                    b'8' => self.restore_cursor(),
                    b'D' => self.line_feed(),
                    b'E' => {
                        self.column_position = 0;
                        self.line_feed();
                    }
                    b'M' => self.reverse_index(),
                    b'Z' => self.set_report(format_args!("\x1b[?1;2c")), // as ESC [ c
                    b'c' => self.reset(),
                    _ => {} // not a sequence we know (ESC \ ends a string): drop it
                }
            }
            EscapeState::Charset(which) => {
                self.charsets.drawing[which] = byte == b'0';
                self.escape = EscapeState::Ground;
            }
            EscapeState::Skip | EscapeState::FunctionKey => self.escape = EscapeState::Ground,
            EscapeState::Osc => {
                self.escape = match byte {
                    b'P' => EscapeState::Palette(0),
                    b'0'..=b'9' => EscapeState::String,
                    // R resets the palette, which never changes here.
                    _ => EscapeState::Ground,
                };
            }
            EscapeState::Palette(seen) => {
                // Taken and dropped: the VGA palette stays as it is.
                self.escape = match byte {
                    b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' if seen < 6 => EscapeState::Palette(seen + 1),
                    _ => EscapeState::Ground,
                };
            }
            EscapeState::String => {}
            EscapeState::CsiIgnore => {
                if !(0x20..=0x3F).contains(&byte) {
                    self.escape = EscapeState::Ground;
                }
            }
            EscapeState::CsiStart | EscapeState::Csi => {
                if self.escape == EscapeState::CsiStart {
                    self.escape = EscapeState::Csi;
                    match byte {
                        b'[' => {
                            self.escape = EscapeState::FunctionKey;
                            return;
                        }
                        b'?' => {
                            self.csi.private = Private::Dec;
                            return;
                        }
                        b'>' | b'=' | b'<' => {
                            self.csi.private = Private::Other;
                            return;
                        }
                        _ => {}
                    }
                }
                let csi = &mut self.csi;
                match byte {
                    b'0'..=b'9' => {
                        if csi.count == 0 {
                            csi.count = 1;
                        }
                        let slot = &mut csi.values[csi.count - 1];
                        *slot = (*slot * 10 + (byte - b'0') as u16).min(9999);
                    }
                    b';' => csi.next(),
                    // ITU-T T.416 colours: 38:2::r:g:b. Anywhere else, ':'
                    // makes the sequence one to ignore.
                    b':' if csi.colour_parts || matches!(csi.current(), 38 | 48 | 58) => {
                        csi.colour_parts = true;
                        csi.next();
                    }
                    0x20..=0x3F => self.escape = EscapeState::CsiIgnore,
                    _ => {
                        self.escape = EscapeState::Ground;
                        let params = self.csi;
                        match params.private {
                            Private::No => self.apply_csi(byte, &params),
                            Private::Dec => self.apply_dec(byte, &params),
                            Private::Other => {}
                        }
                    }
                }
            }
        }
    }

    /// A control character, which does the same inside a sequence as out
    /// of one (Linux's `handle_ascii`), except in a string, where BEL
    /// ends it and the rest are ignored. ESC starts a sequence over; CAN
    /// and SUB cancel one.
    fn control(&mut self, byte: u8) {
        let in_string = matches!(self.escape, EscapeState::String | EscapeState::Osc | EscapeState::Palette(_));
        match byte {
            0x1B => self.escape = EscapeState::Escape,
            0x18 | 0x1A => self.escape = EscapeState::Ground,
            0x07 if in_string => self.escape = EscapeState::Ground,
            _ if in_string => {}

            // A newline also returns to column 0 if the terminal's settings
            // say so (ONLCR), as they do unless a full-screen program has
            // turned it off. Vertical tab and form feed only go down.
            b'\n' if self.newline_returns => self.new_line(),
            b'\n' | 0x0B | 0x0C => self.line_feed(),

            b'\r' => self.column_position = 0,

            b'\t' => {
                let next_stop = (self.column_position / 8 + 1) * 8;
                self.column_position = next_stop.min(BUFFER_WIDTH - 1);
            }

            // Backspace moves left without erasing, as on a VT100; erasing
            // is "\b \b".
            0x08 => {
                self.column_position = self.column_position.min(BUFFER_WIDTH - 1).saturating_sub(1);
            }

            0x0E => self.charsets.current = 1, // SO
            0x0F => self.charsets.current = 0, // SI

            // Other control characters (the bell, ...) do nothing.
            _ => {}
        }
    }

    /// Show `glyph` (a byte of the VGA font) at the cursor and move on,
    /// wrapping to the next line first if the last one filled up.
    fn put_glyph(&mut self, glyph: u8) {
        if self.column_position >= BUFFER_WIDTH {
            self.new_line();
        }
        let attribute = self.attribute();
        self.buffer.chars[self.row][self.column_position].write(ScreenChar {
            ascii_character: glyph,
            color_code: attribute,
        });
        self.column_position += 1;
    }

    /// The colours characters are written in: `color_code`, swapped if
    /// reverse video is on. (VGA's background has only 8 colours; the top
    /// bit means blinking.)
    fn attribute(&self) -> ColorCode {
        let code = self.color_code.0;
        if self.reverse {
            ColorCode(((code & 0x07) << 4) | ((code >> 4) & 0x07))
        } else {
            code_without_blink(code)
        }
    }

    fn blank(&self) -> ScreenChar {
        ScreenChar { ascii_character: b' ', color_code: self.attribute() }
    }

    /// A DEC private sequence (ESC [ ? ...).
    fn apply_dec(&mut self, final_byte: u8, csi: &CsiParams) {
        // ESC [ ? 25 h / l: show or hide the cursor. Other private modes
        // (alternate screen, auto-wrap, ...) are accepted and ignored, as
        // is ESC [ ? n c (the cursor's shape, on Linux).
        if csi.params().contains(&25) {
            match final_byte {
                b'h' => self.cursor_visible = true,
                b'l' => self.cursor_visible = false,
                _ => {}
            }
        }
    }

    fn apply_csi(&mut self, final_byte: u8, csi: &CsiParams) {
        let n = csi.get(0, 1); // a missing count means 1
        let column = self.column_position.min(BUFFER_WIDTH - 1);
        match final_byte {
            b'A' => self.row = self.row.saturating_sub(n),
            b'B' => self.row = (self.row + n).min(BUFFER_HEIGHT - 1),
            b'C' => self.column_position = (column + n).min(BUFFER_WIDTH - 1),
            b'D' => self.column_position = column.saturating_sub(n),
            b'E' => {
                self.row = (self.row + n).min(BUFFER_HEIGHT - 1);
                self.column_position = 0;
            }
            b'F' => {
                self.row = self.row.saturating_sub(n);
                self.column_position = 0;
            }
            b'G' | b'`' => self.column_position = (n - 1).min(BUFFER_WIDTH - 1),
            b'd' => self.row = (n - 1).min(BUFFER_HEIGHT - 1),
            b'H' | b'f' => {
                self.row = (csi.get(0, 1) - 1).min(BUFFER_HEIGHT - 1);
                self.column_position = (csi.get(1, 1) - 1).min(BUFFER_WIDTH - 1);
            }
            b'J' => match csi.first() {
                0 => {
                    self.erase_cells(self.row, column, BUFFER_WIDTH);
                    for row in self.row + 1..BUFFER_HEIGHT {
                        self.erase_cells(row, 0, BUFFER_WIDTH);
                    }
                }
                1 => {
                    for row in 0..self.row {
                        self.erase_cells(row, 0, BUFFER_WIDTH);
                    }
                    self.erase_cells(self.row, 0, column + 1);
                }
                // ESC [ 3 J also forgets the scrollback, as on Linux
                // (`clear` sends it).
                n => {
                    for row in 0..BUFFER_HEIGHT {
                        self.erase_cells(row, 0, BUFFER_WIDTH);
                    }
                    if n == 3 {
                        SCROLLBACK.lock().clear();
                    }
                }
            },
            b'K' => match csi.first() {
                0 => self.erase_cells(self.row, self.column_position.min(BUFFER_WIDTH), BUFFER_WIDTH),
                1 => self.erase_cells(self.row, 0, column + 1),
                _ => self.erase_cells(self.row, 0, BUFFER_WIDTH),
            },
            b'X' => self.erase_cells(self.row, column, (column + n).min(BUFFER_WIDTH)),
            b'P' => {
                // Delete n characters: the rest of the line moves left.
                let n = n.min(BUFFER_WIDTH - column);
                for col in column..BUFFER_WIDTH - n {
                    let moved = self.buffer.chars[self.row][col + n].read();
                    self.buffer.chars[self.row][col].write(moved);
                }
                self.erase_cells(self.row, BUFFER_WIDTH - n, BUFFER_WIDTH);
                self.column_position = column;
            }
            b'@' => {
                // Insert n blanks: the rest of the line moves right.
                let n = n.min(BUFFER_WIDTH - column);
                for col in (column + n..BUFFER_WIDTH).rev() {
                    let moved = self.buffer.chars[self.row][col - n].read();
                    self.buffer.chars[self.row][col].write(moved);
                }
                self.erase_cells(self.row, column, column + n);
                self.column_position = column;
            }
            b'L' | b'M' => {
                // Insert or delete n lines at the cursor, within the
                // scrolling region.
                if (self.scroll_top..=self.scroll_bottom).contains(&self.row) {
                    if final_byte == b'L' {
                        self.scroll_down(self.row, self.scroll_bottom, n);
                    } else {
                        self.scroll_up(self.row, self.scroll_bottom, n);
                    }
                    self.column_position = 0;
                }
            }
            b'S' => self.scroll_up(self.scroll_top, self.scroll_bottom, n),
            b'T' => self.scroll_down(self.scroll_top, self.scroll_bottom, n),
            b'r' => {
                let top = csi.get(0, 1) - 1;
                let bottom = (csi.get(1, BUFFER_HEIGHT) - 1).min(BUFFER_HEIGHT - 1);
                if top < bottom {
                    self.scroll_top = top;
                    self.scroll_bottom = bottom;
                    self.row = 0;
                    self.column_position = 0;
                }
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            b'n' => match csi.first() {
                5 => self.set_report(format_args!("\x1b[0n")),
                6 => self.set_report(format_args!("\x1b[{};{}R", self.row + 1, column + 1)),
                _ => {}
            },
            b'c' => self.set_report(format_args!("\x1b[?1;2c")), // "a VT100 with advanced video"
            b'm' => self.apply_sgr(csi.params()),
            _ => {} // unsupported sequence: swallowed, see EscapeState
        }
    }

    fn apply_sgr(&mut self, params: &[u16]) {
        let mut foreground = self.color_code.0 & 0x0F;
        let mut background = (self.color_code.0 >> 4) & 0x07;
        let params = if params.is_empty() { &[0][..] } else { params };
        let mut i = 0;
        while i < params.len() {
            let param = params[i];
            i += 1;
            match param {
                // 38;5;n and 48;5;n pick one of 256 colours, 38;2;r;g;b and
                // 48;2;r;g;b any colour. VGA has 16 (and 8 backgrounds), so
                // it's the nearest of those, as Linux works it out. A
                // colour with too few parts is skipped.
                38 | 48 => {
                    let rgb = match params.get(i) {
                        Some(5) if i + 1 < params.len() => {
                            i += 2;
                            rgb_of_256(params[i - 1])
                        }
                        Some(2) if i + 3 < params.len() => {
                            i += 4;
                            let channel = |v: u16| v.min(255) as u8;
                            (channel(params[i - 3]), channel(params[i - 2]), channel(params[i - 1]))
                        }
                        _ => {
                            i += 1;
                            continue;
                        }
                    };
                    if param == 38 {
                        let (hue, bright) = foreground_of_rgb(rgb);
                        self.bold = bright;
                        foreground = hue | if bright { 0x08 } else { 0 };
                    } else {
                        background = background_of_rgb(rgb);
                    }
                }
                0 => {
                    self.bold = false;
                    self.reverse = false;
                    foreground = DEFAULT_FOREGROUND;
                    background = DEFAULT_BACKGROUND;
                }
                1 => {
                    self.bold = true;
                    foreground |= 0x08;
                }
                22 => {
                    self.bold = false;
                    foreground &= 0x07;
                }
                7 => self.reverse = true,
                27 => self.reverse = false,
                30..=37 => {
                    foreground = ANSI_TO_VGA[(param - 30) as usize] | if self.bold { 0x08 } else { 0 };
                }
                39 => foreground = DEFAULT_FOREGROUND,
                40..=47 => background = ANSI_TO_VGA[(param - 40) as usize],
                49 => background = DEFAULT_BACKGROUND,
                90..=97 => foreground = ANSI_TO_VGA[(param - 90) as usize] | 0x08,
                100..=107 => background = ANSI_TO_VGA[(param - 100) as usize],
                _ => {} // underline, blink, ...: VGA text mode can't show them
            }
        }
        self.color_code = ColorCode((background << 4) | foreground);
    }

    /// Queue a reply for the program, after any still waiting (see
    /// `take_report`): one write can ask several things. A reply that
    /// doesn't fit is dropped whole, never cut short.
    fn set_report(&mut self, args: fmt::Arguments) {
        struct Buf([u8; 16], usize, bool);
        impl fmt::Write for Buf {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                let bytes = s.as_bytes();
                if self.1 + bytes.len() > self.0.len() {
                    self.2 = false;
                    return Err(fmt::Error);
                }
                self.0[self.1..self.1 + bytes.len()].copy_from_slice(bytes);
                self.1 += bytes.len();
                Ok(())
            }
        }
        let mut reply = Buf([0; 16], 0, true);
        let _ = fmt::write(&mut reply, args);
        let (start, len) = (self.report_len, reply.1);
        if reply.2 && start + len <= REPORT_SIZE {
            self.report[start..start + len].copy_from_slice(&reply.0[..len]);
            self.report_len = start + len;
        }
    }

    fn save_cursor(&mut self) {
        self.saved = SavedCursor {
            row: self.row,
            column: self.column_position,
            color_code: self.color_code,
            bold: self.bold,
            reverse: self.reverse,
            charsets: self.charsets,
        };
    }

    fn restore_cursor(&mut self) {
        let saved = self.saved;
        self.row = saved.row;
        self.column_position = saved.column;
        self.color_code = saved.color_code;
        self.bold = saved.bold;
        self.reverse = saved.reverse;
        self.charsets = saved.charsets;
    }

    /// ESC c: back to how the screen started, and cleared.
    fn reset(&mut self) {
        self.color_code = ColorCode::new(Color::Yellow, Color::Black);
        self.bold = false;
        self.reverse = false;
        self.cursor_visible = true;
        self.charsets = Charsets::START;
        self.scroll_top = 0;
        self.scroll_bottom = BUFFER_HEIGHT - 1;
        for row in 0..BUFFER_HEIGHT {
            self.erase_cells(row, 0, BUFFER_WIDTH);
        }
        self.row = 0;
        self.column_position = 0;
    }

    fn update_hardware_cursor(&mut self) {
        use x86_64::instructions::port::Port;
        let mut index: Port<u8> = Port::new(0x3D4);
        let mut data: Port<u8> = Port::new(0x3D5);

        // Register 0x0A is the cursor's first scan line; bit 5 turns it off.
        // It's hidden while the view is back in the scrollback.
        let visible = self.cursor_visible && !self.viewing_scrollback();
        if !self.cursor_enabled || self.cursor_enabled != visible {
            unsafe {
                index.write(0x0A);
                data.write(if visible { 14 } else { 0x20 });
                index.write(0x0B);
                data.write(15);
            }
        }
        self.cursor_enabled = visible;

        let col = self.column_position.min(BUFFER_WIDTH - 1);
        let position = (self.row * BUFFER_WIDTH + col) as u16;
        unsafe {
            index.write(0x0F);
            data.write((position & 0xFF) as u8);
            index.write(0x0E);
            data.write((position >> 8) as u8);
        }
    }

    pub fn write_string(&mut self, s: &str) {
        for c in s.chars() {
            self.write_char(c);
        }
    }

    /// Carriage return and line feed.
    fn new_line(&mut self) {
        self.column_position = 0;
        self.line_feed();
    }

    /// Down a row, scrolling the region up if the cursor is at its bottom.
    fn line_feed(&mut self) {
        if self.row == self.scroll_bottom {
            self.scroll_up(self.scroll_top, self.scroll_bottom, 1);
        } else if self.row < BUFFER_HEIGHT - 1 {
            self.row += 1;
        }
    }

    /// Up a row, scrolling the region down if the cursor is at its top.
    fn reverse_index(&mut self) {
        if self.row == self.scroll_top {
            self.scroll_down(self.scroll_top, self.scroll_bottom, 1);
        } else {
            self.row = self.row.saturating_sub(1);
        }
    }

    /// Move rows `top..=bottom` up by `n`, blanking the rows that open up
    /// at the bottom. When the whole screen scrolls, the rows that leave
    /// the top are kept in the scrollback; a scrolling region's (a
    /// full-screen program's) aren't, as on Linux.
    fn scroll_up(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        if top == 0 && bottom == BUFFER_HEIGHT - 1 && SCROLLBACK.lock().enabled() {
            let mut scrollback = SCROLLBACK.lock();
            for row in 0..n {
                let mut line = [ScreenChar::NONE; BUFFER_WIDTH];
                for (col, cell) in line.iter_mut().enumerate() {
                    *cell = self.buffer.chars[row][col].read();
                }
                scrollback.push(&line);
            }
        }
        for row in top..bottom + 1 - n {
            self.copy_row(row + n, row);
        }
        for row in bottom + 1 - n..=bottom {
            self.erase_cells(row, 0, BUFFER_WIDTH);
        }
    }

    /// Move rows `top..=bottom` down by `n`, blanking the rows that open
    /// up at the top.
    fn scroll_down(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        for row in (top + n..=bottom).rev() {
            self.copy_row(row - n, row);
        }
        for row in top..top + n {
            self.erase_cells(row, 0, BUFFER_WIDTH);
        }
    }

    fn copy_row(&mut self, from: usize, to: usize) {
        for col in 0..BUFFER_WIDTH {
            let character = self.buffer.chars[from][col].read();
            self.buffer.chars[to][col].write(character);
        }
    }

    /// Blank columns `from..to` of `row`.
    fn erase_cells(&mut self, row: usize, from: usize, to: usize) {
        let blank = self.blank();
        for col in from..to {
            self.buffer.chars[row][col].write(blank);
        }
    }
}

// ------------------------------------------------------------------
// SCROLLBACK — the lines that scrolled off the top, for Shift+PageUp
// ------------------------------------------------------------------

impl ScreenChar {
    const NONE: ScreenChar = ScreenChar { ascii_character: 0, color_code: ColorCode(0) };
}

/// How many lines that scrolled off the top are kept.
const SCROLLBACK_LINES: usize = 1000;
/// Lines that fit in a 4 KiB frame (160 bytes each).
const LINES_PER_FRAME: usize = 4096 / (BUFFER_WIDTH * 2);
/// Frames for the lines, plus one for a copy of the live screen.
const SCROLLBACK_FRAMES: usize = SCROLLBACK_LINES.div_ceil(LINES_PER_FRAME) + 1;

type Line = [ScreenChar; BUFFER_WIDTH];

/// The lines that scrolled off the top of the screen, as a ring, and what
/// is shown while looking back through them, as the Linux console's
/// Shift+PageUp and Shift+PageDown do. While looking back, the screen
/// shows old lines and the live screen is kept aside; any output or
/// other keypress puts it back first. Only touched with `WRITER` locked
/// (and always locked after it).
///
/// The lines are kept in frames from the frame allocator
/// (`enable_scrollback`), reached through the mapping of all physical
/// memory: output is written under whatever page table is active, a
/// program's included, which maps that but not the kernel's heap. (In the
/// kernel image they would push it past 0x400000, where programs are
/// linked.) Until then, nothing is kept.
struct Scrollback {
    /// Each frame's address in the physical-memory mapping; 0 before
    /// `enable_scrollback`. The last one holds the live screen.
    frames: [u64; SCROLLBACK_FRAMES],
    /// The oldest line's index, and how many are kept.
    start: usize,
    len: usize,
    /// How many lines back the view is; 0 for the live screen.
    offset: usize,
}

impl Scrollback {
    const fn new() -> Scrollback {
        Scrollback { frames: [0; SCROLLBACK_FRAMES], start: 0, len: 0, offset: 0 }
    }

    fn enabled(&self) -> bool {
        self.frames[0] != 0
    }

    /// Where line slot `slot` (0..SCROLLBACK_LINES) is stored.
    fn slot(&mut self, slot: usize) -> &mut Line {
        let address = self.frames[slot / LINES_PER_FRAME] + ((slot % LINES_PER_FRAME) * BUFFER_WIDTH * 2) as u64;
        // A frame of ours, mapped for as long as the kernel runs.
        unsafe { &mut *(address as *mut Line) }
    }

    /// Row `row` of the copy of the live screen.
    fn live(&mut self, row: usize) -> &mut Line {
        let address = self.frames[SCROLLBACK_FRAMES - 1] + (row * BUFFER_WIDTH * 2) as u64;
        unsafe { &mut *(address as *mut Line) }
    }

    fn push(&mut self, line: &Line) {
        if !self.enabled() {
            return;
        }
        if self.len < SCROLLBACK_LINES {
            let slot = (self.start + self.len) % SCROLLBACK_LINES;
            *self.slot(slot) = *line;
            self.len += 1;
        } else {
            let slot = self.start;
            *self.slot(slot) = *line;
            self.start = (self.start + 1) % SCROLLBACK_LINES;
        }
    }

    /// The `i`th line kept, oldest first.
    fn line(&mut self, i: usize) -> Line {
        let slot = (self.start + i) % SCROLLBACK_LINES;
        *self.slot(slot)
    }

    /// Forget every line kept. Only from output, which has put the live
    /// screen back first.
    fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }
}

/// Start keeping what scrolls off the top, in frames from `frames` (the
/// boot code's frame allocator), reached at `physical_memory_offset`.
/// Without enough frames, nothing is kept.
pub fn enable_scrollback(
    physical_memory_offset: x86_64::VirtAddr,
    frames: &mut impl x86_64::structures::paging::FrameAllocator<x86_64::structures::paging::Size4KiB>,
) {
    let mut addresses = [0u64; SCROLLBACK_FRAMES];
    for address in addresses.iter_mut() {
        let Some(frame) = frames.allocate_frame() else { return };
        *address = physical_memory_offset.as_u64() + frame.start_address().as_u64();
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let _writer = WRITER.lock(); // the order every user takes the locks in
        SCROLLBACK.lock().frames = addresses;
    });
}

static SCROLLBACK: Mutex<Scrollback> = Mutex::new(Scrollback::new());

impl Writer {
    /// Move the view `delta` lines back into the scrollback (negative:
    /// forward, towards the live screen), within what's kept.
    fn scroll_view(&mut self, delta: isize) {
        let mut scrollback = SCROLLBACK.lock();
        if !scrollback.enabled() {
            return;
        }
        let was = scrollback.offset;
        let offset = (was as isize + delta).clamp(0, scrollback.len as isize) as usize;
        if offset == was {
            return;
        }
        if was == 0 {
            // Leaving the live screen: keep it, and hide the cursor.
            for row in 0..BUFFER_HEIGHT {
                for col in 0..BUFFER_WIDTH {
                    scrollback.live(row)[col] = self.buffer.chars[row][col].read();
                }
            }
        }
        scrollback.offset = offset;
        // Line `i` of everything (the scrollback, then the live screen)
        // is shown at row `i - first`.
        let first = scrollback.len - offset;
        for row in 0..BUFFER_HEIGHT {
            let i = first + row;
            let kept = scrollback.len;
            let line = if i < kept { scrollback.line(i) } else { *scrollback.live(i - kept) };
            for (col, &cell) in line.iter().enumerate() {
                self.buffer.chars[row][col].write(cell);
            }
        }
        drop(scrollback);
        self.update_hardware_cursor();
    }

    /// Back to the live screen, if the view is in the scrollback.
    fn scroll_to_live(&mut self) {
        let offset = SCROLLBACK.lock().offset;
        if offset > 0 {
            self.scroll_view(-(offset as isize));
        }
    }

    fn viewing_scrollback(&self) -> bool {
        SCROLLBACK.lock().offset > 0
    }
}

/// Shift+PageUp: half a screen back into the lines that scrolled off.
pub fn scroll_back() {
    x86_64::instructions::interrupts::without_interrupts(|| WRITER.lock().scroll_view(BUFFER_HEIGHT as isize / 2));
}

/// Shift+PageDown: half a screen forward, towards the live screen.
pub fn scroll_forward() {
    x86_64::instructions::interrupts::without_interrupts(|| WRITER.lock().scroll_view(-(BUFFER_HEIGHT as isize / 2)));
}

/// Back to the live screen (any other key does this).
pub fn scroll_to_live() {
    x86_64::instructions::interrupts::without_interrupts(|| WRITER.lock().scroll_to_live());
}

/// A colour code with VGA's blink bit cleared (it would blink, not show a
/// bright background).
/// One of the 256 colours of 38;5;n as red, green and blue: the 16 basic
/// ones, then a 6x6x6 cube, then 24 greys, with the values Linux's
/// console gives them.
fn rgb_of_256(index: u16) -> (u8, u8, u8) {
    let i = index.min(255) as u32;
    let level = |v: u32| (v * 255 / 6) as u8;
    match i {
        0..=7 => {
            let on = |bit: u32| if i & bit != 0 { 0xAA } else { 0 };
            (on(1), on(2), on(4))
        }
        8..=15 => {
            let on = |bit: u32| if i & bit != 0 { 0xFF } else { 0x55 };
            (on(1), on(2), on(4))
        }
        16..=231 => {
            let cube = i - 16;
            (level(cube / 36), level(cube / 6 % 6), level(cube % 6))
        }
        _ => {
            let grey = (i * 10 - 2312) as u8;
            (grey, grey, grey)
        }
    }
}

/// The nearest of VGA's 8 foreground hues (red 4, green 2, blue 1) to a
/// colour, and whether it needs the bright version: a channel counts if
/// it's more than half the brightest one; a dim grey is bright black, and
/// anything with a channel past 0xAA is bright (as Linux's
/// `rgb_foreground` decides).
fn foreground_of_rgb((r, g, b): (u8, u8, u8)) -> (u8, bool) {
    let max = r.max(g).max(b);
    let hue = (if r > max / 2 { 4 } else { 0 }) | (if g > max / 2 { 2 } else { 0 }) | (if b > max / 2 { 1 } else { 0 });
    if hue == 7 && max <= 0x55 {
        (0, true)
    } else {
        (hue, max > 0xAA)
    }
}

/// The nearest of VGA's 8 backgrounds, erring dark: a channel counts from
/// half up.
fn background_of_rgb((r, g, b): (u8, u8, u8)) -> u8 {
    ((r >> 7) << 2) | ((g >> 7) << 1) | (b >> 7)
}

/// The characters of code page 437, the VGA text font, from 0x80 up.
const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å',
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ',
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»',
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐',
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧',
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀',
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩',
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{A0}',
];

/// The pictures code page 437 has at 0x01-0x1F (and 0x7F), which the
/// font can show though those bytes are control characters.
const CP437_LOW: [(char, u8); 32] = [
    ('☺', 0x01), ('☻', 0x02), ('♥', 0x03), ('♦', 0x04), ('♣', 0x05), ('♠', 0x06), ('•', 0x07), ('◘', 0x08),
    ('○', 0x09), ('◙', 0x0A), ('♂', 0x0B), ('♀', 0x0C), ('♪', 0x0D), ('♫', 0x0E), ('☼', 0x0F), ('►', 0x10),
    ('◄', 0x11), ('↕', 0x12), ('‼', 0x13), ('¶', 0x14), ('§', 0x15), ('▬', 0x16), ('↨', 0x17), ('↑', 0x18),
    ('↓', 0x19), ('→', 0x1A), ('←', 0x1B), ('∟', 0x1C), ('↔', 0x1D), ('▲', 0x1E), ('▼', 0x1F), ('⌂', 0x7F),
];

/// Other characters Linux's map for this font (cp437.uni) shows with one
/// of its glyphs: accented capitals as the plain letter, a few lookalikes,
/// and U+FFFD as the square.
const CP437_ALIASES: [(char, u8); 46] = [
    ('◆', 0x04), ('¤', 0x0F), ('▶', 0x10), ('◀', 0x11), ('¨', b'"'), ('´', b'\''), ('¸', b','), ('\u{AD}', b'-'),
    ('À', b'A'), ('Á', b'A'), ('Â', b'A'), ('Ã', b'A'), ('©', b'C'), ('Ð', b'D'), ('È', b'E'), ('Ê', b'E'),
    ('Ë', b'E'), ('Ì', b'I'), ('Í', b'I'), ('Î', b'I'), ('Ï', b'I'), ('\u{212A}', b'K'), ('Ò', b'O'), ('Ó', b'O'),
    ('Ô', b'O'), ('Õ', b'O'), ('®', b'R'), ('Ù', b'U'), ('Ú', b'U'), ('Û', b'U'), ('Ý', b'Y'), ('⎽', b'_'),
    ('ã', b'a'), ('õ', b'o'), ('×', b'x'), ('ý', b'y'), ('¦', b'|'), ('\u{212B}', 0x8F), ('β', 0xE1), ('μ', 0xE6),
    ('Ø', 0xE8), ('\u{2126}', 0xEA), ('ð', 0xEB), ('ø', 0xED), ('∈', 0xEE), ('\u{FFFD}', 0xFE),
];

/// The VGA font's glyph for `c`, or the square (0xFE) if it has none.
fn cp437_glyph(c: char) -> u8 {
    if let Some(i) = CP437_HIGH.iter().position(|&h| h == c) {
        return 0x80 + i as u8;
    }
    CP437_LOW.iter().chain(&CP437_ALIASES).find(|&&(u, _)| u == c).map_or(0xFE, |&(_, glyph)| glyph)
}

fn code_without_blink(code: u8) -> ColorCode {
    ColorCode(code & 0x7F)
}

// By implementing fmt::Write for Writer, we're telling Rust:
// "Writer knows how to accept formatted text."
//
// The contract: we provide write_str(), and Rust gives us write_fmt() for free.
// write_fmt() is what powers the write!/println! macros.
//
// Chain: println!() → format_args!() → write_fmt() → write_str() → write_string() → write_byte()
impl fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Just hand off to our existing write_string method
        self.write_string(s);
        // Ok(()) means "success, nothing to return" — VGA writes never fail
        Ok(())
    }
}

// ------------------------------------------------------------------
// GLOBAL WRITER — one shared Writer for the whole kernel
// ------------------------------------------------------------------

// lazy_static! creates a global variable that initializes the first time it's accessed,
// not at compile time. We need this because:
//   1. Rust can't convert raw pointers (0xb8000) to references at compile time
//   2. We need the Writer to exist for the entire program lifetime
lazy_static! {
    // Mutex wraps Writer so only one piece of code can write to the screen at a time.
    // Without Mutex, two things could write simultaneously and corrupt the output.
    pub static ref WRITER: Mutex<Writer> = Mutex::new(Writer {
        column_position: 0, // start at the leftmost column
        row: BUFFER_HEIGHT - 1, // of the bottom row; output scrolls up from there
        reverse: false,
        color_code: ColorCode::new(Color::Yellow, Color::Black), // yellow text on black background
        // This is where the magic happens:
        // Cast the integer 0xb8000 to a raw mutable pointer to Buffer,
        // then dereference and borrow it as a mutable reference.
        // unsafe is required because we're telling Rust "trust me, this address is valid."
        buffer: unsafe { &mut *(0xb8000 as *mut Buffer) },
        escape: EscapeState::Ground,
        csi: CsiParams::EMPTY,
        bold: false,
        cursor_enabled: false,
        cursor_visible: true,
        saved: SavedCursor {
            row: 0,
            column: 0,
            color_code: ColorCode::new(Color::Yellow, Color::Black),
            bold: false,
            reverse: false,
            charsets: Charsets::START,
        },
        scroll_top: 0,
        scroll_bottom: BUFFER_HEIGHT - 1,
        report: [0; REPORT_SIZE],
        report_len: 0,
        utf8: Utf8::EMPTY,
        charsets: Charsets::START,
        newline_returns: true,
    });
}

// ------------------------------------------------------------------
// MACROS — the println! and print! you use everywhere
// ------------------------------------------------------------------

// print! macro — prints without a newline
// ($($arg:tt)*) matches anything you type inside print!(...)
// It passes everything to _print via format_args! which handles formatting
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::vga_buffer::_print(format_args!($($arg)*)));
}

// println! macro — prints with a newline at the end
// Rule 1: println!() with no args → just print a newline
// Rule 2: println!("hello {}", value) → format and print with newline
#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}

#[doc(hidden)]
/// The column the next character will be written at (0-79). The terminal
/// (src/tty.rs) notes it when a line of input starts, to know how far back
/// to move when erasing a tab.
pub fn cursor_column() -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| WRITER.lock().column_position.min(BUFFER_WIDTH - 1))
}

/// A reply the screen owes the program that wrote to it (the answer to
/// ESC [ 6 n, "where is the cursor?"), if any: the terminal feeds it back
/// as input, as a real terminal would.
pub fn take_report() -> Option<([u8; REPORT_SIZE], usize)> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        let len = core::mem::take(&mut writer.report_len);
        (len > 0).then_some((writer.report, len))
    })
}

/// A program's output, as bytes: UTF-8, decoded across calls
/// (`Writer::write_utf8_byte`). `newline_returns` is the terminal's ONLCR.
pub fn write_bytes(bytes: &[u8], newline_returns: bool) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        writer.scroll_to_live();
        writer.newline_returns = newline_returns;
        for &byte in bytes {
            writer.write_utf8_byte(byte);
        }
        writer.newline_returns = true; // for the kernel's own messages
        writer.update_hardware_cursor();
    });
}

pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;

    // We use interrupts::without_interrupts to avoid deadlocks.
    // If an interrupt occurred while we have the WRITER locked,
    // and the handler also tried to write to the screen, it would hang forever.
    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        // Output shows on the live screen: back to it first.
        writer.scroll_to_live();
        writer.write_fmt(args).unwrap();
        writer.update_hardware_cursor();
    });
}

// ------------------------------------------------------------------
// TESTS
// ------------------------------------------------------------------

// Basic test — just check that println! doesn't crash
#[test_case]
fn test_println_simple() {
    println!("test_println_simple output");
}

// Stress test — print 200 lines to make sure scrolling works
#[test_case]
fn test_println_many() {
    for _ in 0..200 {
        println!("test_println_many output");
    }
}

// Backspace test — backspace moves the cursor back without erasing (as on
// a VT100), "\b \b" erases, and backspacing at column 0 is a harmless
// no-op rather than underflowing.
#[test_case]
fn test_backspace_erases_last_char() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        writer.new_line(); // start on a fresh, known-blank line
        let start_column = writer.column_position;

        writer.write_byte(b'x');
        writer.write_byte(0x08);

        assert_eq!(writer.column_position, start_column);
        let row = writer.row;
        assert_eq!(writer.buffer.chars[row][start_column].read().ascii_character, b'x');
        writer.write_string("\x08 \x08");
        assert_eq!(writer.buffer.chars[row][start_column].read().ascii_character, b' ');

        // Backspacing again, now at column 0, must not panic or underflow.
        writer.write_byte(0x08);
        assert_eq!(writer.column_position, start_column);
    });
}

// Escape-sequence test — ESC[nD moves left without erasing, ESC[C moves
// right, ESC[K blanks from the cursor to the end of the line, and an
// unsupported sequence is swallowed rather than printed.
#[test_case]
fn test_cursor_escape_sequences() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        writer.new_line();
        let row = BUFFER_HEIGHT - 1;
        let cell = |writer: &Writer, col: usize| writer.buffer.chars[row][col].read().ascii_character;

        writer.write_string("abcd");
        writer.write_string("\x1b[3D"); // back to just after 'a'
        assert_eq!(writer.column_position, 1);
        assert_eq!(cell(&writer, 3), b'd'); // moving left erased nothing

        writer.write_string("\x1b[C"); // default count of 1
        assert_eq!(writer.column_position, 2);

        writer.write_string("\x1b[K"); // erase "cd", cursor stays
        assert_eq!(writer.column_position, 2);
        assert_eq!(cell(&writer, 1), b'b');
        assert_eq!(cell(&writer, 2), b' ');
        assert_eq!(cell(&writer, 3), b' ');

        writer.write_string("\x1b[99D"); // clamps at column 0
        assert_eq!(writer.column_position, 0);

        writer.write_string("\x1b[5mX"); // unsupported: swallowed, X still prints
        assert_eq!(cell(&writer, 0), b'X');
        assert_eq!(writer.column_position, 1);
    });
}

// Correctness test — print a string then verify it actually appears in the VGA buffer.
// After println!, the string should be on row BUFFER_HEIGHT - 2
// (because println adds a newline, pushing it one row up from the bottom).
#[test_case]
fn test_println_output() {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;

    let s = "Some test string that fits on a single line";
    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        writeln!(writer, "\n{}", s).expect("writeln failed");
        for (i, c) in s.chars().enumerate() {
            let screen_char = writer.buffer.chars[BUFFER_HEIGHT - 2][i].read();
            assert_eq!(char::from(screen_char.ascii_character), c);
        }
    });
}

#[test_case]
fn test_color_escape_sequences() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        writer.new_line();
        let row = BUFFER_HEIGHT - 1;
        let cell = |writer: &Writer, col: usize| writer.buffer.chars[row][col].read();

        // A carriage return goes back to column 0 without erasing.
        writer.write_string("xy\rZ");
        assert_eq!(cell(&writer, 0).ascii_character, b'Z');
        assert_eq!(cell(&writer, 1).ascii_character, b'y');
        writer.new_line();

        // `ls` colours a directory as bold blue: ESC [ 1 ; 34 m.
        writer.write_string("\x1b[1;34mD\x1b[0mf\x1b[31;42mr\x1b[m\x1b[?25lz");
        let light_blue = ColorCode::new(Color::LightBlue, Color::Black);
        assert_eq!(cell(&writer, 0).ascii_character, b'D');
        assert_eq!(cell(&writer, 0).color_code, light_blue);
        assert_eq!(cell(&writer, 1).ascii_character, b'f');
        assert_eq!(cell(&writer, 1).color_code, ColorCode::new(Color::Yellow, Color::Black));
        assert_eq!(cell(&writer, 2).color_code, ColorCode::new(Color::Red, Color::Green));
        // ESC [ m resets; ESC [ ? 25 l (hide cursor) is swallowed whole.
        assert_eq!(cell(&writer, 3).ascii_character, b'z');
        assert_eq!(cell(&writer, 3).color_code, ColorCode::new(Color::Yellow, Color::Black));
        assert_eq!(writer.column_position, 4);
    });
}

#[test_case]
fn test_line_drawing() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        writer.new_line();
        let row = BUFFER_HEIGHT - 1;
        let glyph = |writer: &Writer, col: usize| writer.buffer.chars[row][col].read().ascii_character;
        // G1 by SO, back by SI; then G0 itself, saved and restored.
        writer.write_string("q\x0eqxA\x0fq\x1b(0lk\x1b7\x1b(Bl\x1b8j\x1b(Bj");
        let shown: [u8; 9] = core::array::from_fn(|col| glyph(&writer, col));
        assert_eq!(shown, [b'q', 0xC4, 0xB3, b'A', b'q', 0xDA, 0xBF, 0xD9, b'j']);

        // A newline that only goes down, as with ONLCR off.
        writer.newline_returns = false;
        writer.write_string("\r\nab\nc");
        writer.newline_returns = true;
        assert_eq!(glyph(&writer, 2), b'c');
        assert_eq!(writer.column_position, 3);
    });
}

#[test_case]
fn test_tab_stops() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        writer.new_line();
        writer.write_string("1\tab\tc");
        let row = BUFFER_HEIGHT - 1;
        assert_eq!(writer.buffer.chars[row][8].read().ascii_character, b'a');
        assert_eq!(writer.buffer.chars[row][16].read().ascii_character, b'c');
        assert_eq!(writer.buffer.chars[row][1].read().ascii_character, b' ');
    });
}

// Full-screen test — what vi, less and top rely on: positioning, erasing
// to the end of the screen, inserting and deleting lines and characters,
// a scrolling region, reverse video, and reporting the cursor position.
#[test_case]
fn test_full_screen_sequences() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        let cell = |writer: &Writer, row: usize, col: usize| writer.buffer.chars[row][col].read().ascii_character;

        writer.write_string("\x1b[H\x1b[2J"); // home, clear
        assert_eq!((writer.row, writer.column_position), (0, 0));
        writer.write_string("\x1b[3;5Hhello"); // row 3, column 5 (1-based)
        assert_eq!(cell(&writer, 2, 4), b'h');
        assert_eq!((writer.row, writer.column_position), (2, 9));

        writer.write_string("\x1b[3;6H\x1b[2P"); // delete "el"
        assert_eq!(cell(&writer, 2, 5), b'l');
        assert_eq!(cell(&writer, 2, 6), b'o');
        writer.write_string("\x1b[@"); // insert a blank before "lo"
        assert_eq!(cell(&writer, 2, 5), b' ');
        assert_eq!(cell(&writer, 2, 6), b'l');

        // Insert a line at row 2: "hello" moves down to row 4.
        writer.write_string("\x1b[2;1H\x1b[L");
        assert_eq!(cell(&writer, 3, 4), b'h');
        writer.write_string("\x1b[M"); // and delete it again
        assert_eq!(cell(&writer, 2, 4), b'h');

        // A scrolling region of rows 2-4: a line feed at row 4 scrolls only
        // those, leaving row 1 alone.
        writer.write_string("\x1b[1;1Htop\x1b[2;4r\x1b[4;1H\n");
        assert_eq!(cell(&writer, 0, 0), b't');
        assert_eq!(cell(&writer, 1, 4), b'h'); // row 3 moved up to row 2
        writer.write_string("\x1b[r"); // whole screen again

        writer.write_string("\x1b[5;1H\x1b[7mR\x1b[27mN");
        let normal = ColorCode::new(Color::Yellow, Color::Black);
        assert_eq!(writer.buffer.chars[4][0].read().color_code, ColorCode::new(Color::Black, Color::Brown));
        assert_eq!(writer.buffer.chars[4][1].read().color_code, normal);

        writer.write_string("\x1b[7;12H\x1b[6n");
        assert_eq!(&writer.report[..writer.report_len], b"\x1b[7;12R");
        writer.report_len = 0;

        writer.write_string("\x1b[J"); // erase from the cursor to the end
        assert_eq!(cell(&writer, 4, 0), b'R');
        writer.write_string("\x1b[1;1H\x1b[J");
        assert_eq!(cell(&writer, 4, 0), b' ');

        // Leave the cursor on the bottom row, where the other tests expect it.
        writer.write_string("\x1b[25;1H");
    });
}

// What Neovim sends a terminal, as the Linux console takes it: string
// sequences (OSC, DCS, APC, PM) swallowed up to BEL or ESC \, a ':' that
// isn't in a colour making the whole sequence one to ignore, a sequence
// with an intermediate byte ignored, private ones with > ignored, control
// characters working inside a sequence, and two queries in one write
// both answered, in order.
#[test_case]
fn test_sequences_swallowed() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        let cell = |writer: &Writer, col: usize| writer.buffer.chars[0][col].read();
        let normal = ColorCode::new(Color::Yellow, Color::Black);
        writer.write_string("\x1b[H\x1b[2J");
        writer.write_string("a\x1bP+q4D73\x1b\\b\x1b]11;?\x07c\x1b]0;title \u{263A}\x1b\\d\x1b_apc\x1b\\e\x1b^pm\x07f");
        assert_eq!((cell(&writer, 0).ascii_character, cell(&writer, 5).ascii_character), (b'a', b'f'));
        assert_eq!(writer.column_position, 6);
        writer.write_string("\x1b]P0ff8800g\x1b]Rh\x1b]xi"); // palette, reset, and ESC ] x (just ends)
        assert_eq!(cell(&writer, 6).ascii_character, b'g');
        assert_eq!(cell(&writer, 7).ascii_character, b'h');
        assert_eq!(cell(&writer, 8).ascii_character, b'i');

        writer.write_string("\x1b[4:3mj"); // underline style: ignored, colours unchanged
        assert_eq!(cell(&writer, 9).color_code, normal);
        writer.write_string("\x1b[2 qk\x1b[>4;0ml\x1b[?2026$pm"); // DECSCUSR, XTMODKEYS, DECRQM
        assert_eq!(cell(&writer, 10).ascii_character, b'k');
        assert_eq!(cell(&writer, 11).ascii_character, b'l');
        assert_eq!(cell(&writer, 12).ascii_character, b'm');
        assert_eq!(cell(&writer, 12).color_code, normal);

        writer.write_string("\x1b[1\x08;2Hn"); // backspace inside, still row 1 column 2
        assert_eq!((writer.row, writer.column_position), (0, 2));
        assert_eq!(cell(&writer, 1).ascii_character, b'n');
        writer.write_string("\x1b[3\x18o"); // CAN cancels: 'o' is printed
        assert_eq!(cell(&writer, 2).ascii_character, b'o');

        writer.report_len = 0;
        writer.write_string("\x1b[c\x1b[5n\x1b[6n");
        assert_eq!(&writer.report[..writer.report_len], b"\x1b[?1;2c\x1b[0n\x1b[1;4R");
        writer.report_len = 0;
        writer.write_string("\x1b[25;1H");
    });
}

// Colours past VGA's 16: 256-colour and 24-bit ones, with ';' or ':'
// between their parts, come out as the nearest VGA colour, as on Linux;
// one with too few parts is skipped.
#[test_case]
fn test_extended_colours() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        let colour = |writer: &Writer, col: usize| writer.buffer.chars[0][col].read().color_code;
        writer.write_string("\x1b[H\x1b[2J");
        writer.write_string("\x1b[38;2;224;226;234;48;2;20;22;27ma"); // Neovim's default: bright white on black
        assert_eq!(colour(&writer, 0), ColorCode::new(Color::White, Color::Black));
        writer.write_string("\x1b[38:2:255:0:0mb"); // ':' between the parts
        assert_eq!(colour(&writer, 1), ColorCode::new(Color::LightRed, Color::Black));
        writer.write_string("\x1b[0;38;5;2;48;5;4mc"); // 256-colour green on blue
        assert_eq!(colour(&writer, 2), ColorCode::new(Color::Green, Color::Blue));
        writer.write_string("\x1b[38;5;244md"); // a mid grey
        assert_eq!(colour(&writer, 3), ColorCode::new(Color::LightGray, Color::Blue));
        writer.write_string("\x1b[38;5;236me"); // a dark grey: bright black
        assert_eq!(colour(&writer, 4), ColorCode::new(Color::DarkGray, Color::Blue));
        writer.write_string("\x1b[0;48;2;200;0;0;31mf"); // red background, then 31 still applies
        assert_eq!(colour(&writer, 5), ColorCode::new(Color::Red, Color::Red));
        writer.write_string("\x1b[0;38;2;9;9m\x1b[32mg"); // too few parts: skipped
        assert_eq!(colour(&writer, 6), ColorCode::new(Color::Green, Color::Black));
        writer.write_string("\x1b[0m\x1b[25;1H");
    });
}

// Text that isn't ASCII: UTF-8, split anywhere between writes, shown with
// the VGA font's own glyph for it (code page 437), the square for one it
// hasn't got, and U+FFFD (the square) for bytes that aren't UTF-8.
#[test_case]
fn test_utf8_glyphs() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        let glyph = |writer: &Writer, col: usize| writer.buffer.chars[0][col].read().ascii_character;
        writer.write_string("\x1b[H\x1b[2J");
        for &byte in "─│é■".as_bytes() {
            writer.write_utf8_byte(byte);
        }
        assert_eq!([glyph(&writer, 0), glyph(&writer, 1), glyph(&writer, 2), glyph(&writer, 3)], [0xC4, 0xB3, 0x82, 0xFE]);
        // A character split across two writes, then one there's no glyph for.
        writer.write_utf8_byte(0xE2);
        writer.write_utf8_byte(0x94);
        assert_eq!(writer.column_position, 4);
        writer.write_utf8_byte(0x80); // U+2500 again
        assert_eq!(glyph(&writer, 4), 0xC4);
        writer.write_string("\u{4E2D}☺À");
        assert_eq!([glyph(&writer, 5), glyph(&writer, 6), glyph(&writer, 7)], [0xFE, 0x01, b'A']);
        // Not UTF-8: a stray continuation byte, an overlong form, and a
        // sequence cut short by an ASCII byte (which still shows).
        for &byte in &[0x80u8, 0xC0, 0xAF, 0xE2, 0x94, b'z'] {
            writer.write_utf8_byte(byte);
        }
        assert_eq!(glyph(&writer, 8), 0xFE);
        assert_eq!(glyph(&writer, 9), 0xFE);
        assert_eq!(glyph(&writer, 10), 0xFE);
        assert_eq!(glyph(&writer, 11), 0xFE);
        assert_eq!(glyph(&writer, 12), b'z');
        writer.write_string("\x1b[25;1H");
    });
}

// Scrollback: lines that scroll off the top are kept, Shift+PageUp shows
// them half a screen at a time, the live screen comes back as it was, and
// a scrolling region (a full-screen program's) keeps nothing.
#[test_case]
fn test_scrollback() {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;

    let row_text = |writer: &Writer, row: usize| -> [u8; 8] {
        core::array::from_fn(|col| writer.buffer.chars[row][col].read().ascii_character)
    };
    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        write!(writer, "\x1b[3J\x1b[2J\x1b[H").unwrap(); // nothing kept yet
        for i in 0..40 {
            write!(writer, "line {:02}\n", i).unwrap();
        }
        // The cursor is on row 24, below "line 39"; "line 00".."line 15"
        // scrolled off.
        let live_top = row_text(&writer, 0);
        assert_eq!(&live_top, b"line 16 ");
        assert_eq!(SCROLLBACK.lock().len, 16);

        writer.scroll_view(BUFFER_HEIGHT as isize / 2); // 12 back
        assert_eq!(&row_text(&writer, 0), b"line 04 ");
        assert_eq!(&row_text(&writer, 12), b"line 16 ");
        writer.scroll_view(100); // no further than the oldest line
        assert_eq!(&row_text(&writer, 0), b"line 00 ");

        writer.scroll_to_live();
        assert_eq!(row_text(&writer, 0), live_top);
        assert_eq!(&row_text(&writer, 23), b"line 39 ");

        // In a scrolling region, nothing is kept.
        write!(writer, "\x1b[2;10r\x1b[10;1H").unwrap();
        for _ in 0..5 {
            write!(writer, "\n").unwrap();
        }
        write!(writer, "\x1b[r").unwrap();
        assert_eq!(SCROLLBACK.lock().len, 16);

        write!(writer, "\x1b[3J").unwrap();
        assert_eq!(SCROLLBACK.lock().len, 0);
        // Leave the cursor on the bottom row, where the other tests expect it.
        write!(writer, "\x1b[25;1H").unwrap();
    });
}
