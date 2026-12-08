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
    report: [u8; 16],       // a reply the terminal owes the program (ESC [ 6 n),
    report_len: usize,      //   collected by take_report()
}

#[derive(Debug, Clone, Copy)]
struct SavedCursor {
    row: usize,
    column: usize,
    color_code: ColorCode,
    bold: bool,
    reverse: bool,
}

// The writer understands the VT100 escape sequences that full-screen
// programs (vi, less, top) and line editors use, as the Linux console
// does (console_codes(4)): cursor movement and positioning, erasing,
// inserting and deleting characters and lines, scrolling regions,
// colours and reverse video, saving the cursor, and reporting its
// position. Anything else is swallowed whole rather than printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscapeState {
    Ground,             // not in a sequence: bytes are ordinary output
    Escape,             // just saw ESC (0x1B)
    Csi,                // inside ESC [ ..., collecting parameters into `csi`
    Charset,            // ESC ( or ESC ): one more byte (the character set) to swallow
}

#[derive(Debug, Clone, Copy)]
struct CsiParams {
    values: [u16; 8],
    count: usize,  // how many have been started (the last may still be growing)
    private: bool, // ESC [ ? ...: a DEC private mode
}

impl CsiParams {
    const EMPTY: CsiParams = CsiParams { values: [0; 8], count: 0, private: false };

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
    pub fn write_byte(&mut self, byte: u8) {
        match self.escape {
            EscapeState::Ground => {}
            EscapeState::Escape => {
                self.escape = EscapeState::Ground;
                match byte {
                    b'[' => {
                        self.csi = CsiParams::EMPTY;
                        self.escape = EscapeState::Csi;
                    }
                    b'(' | b')' => self.escape = EscapeState::Charset,
                    b'7' => self.save_cursor(),
                    b'8' => self.restore_cursor(),
                    b'D' => self.line_feed(),
                    b'E' => {
                        self.column_position = 0;
                        self.line_feed();
                    }
                    b'M' => self.reverse_index(),
                    b'c' => self.reset(),
                    _ => {} // not a sequence we know; drop it
                }
                return;
            }
            EscapeState::Charset => {
                self.escape = EscapeState::Ground;
                return;
            }
            EscapeState::Csi => {
                let csi = &mut self.csi;
                match byte {
                    b'0'..=b'9' => {
                        if csi.count == 0 {
                            csi.count = 1;
                        }
                        let slot = &mut csi.values[csi.count - 1];
                        *slot = (*slot * 10 + (byte - b'0') as u16).min(9999);
                    }
                    b';' => {
                        if csi.count == 0 {
                            csi.count = 1; // a leading ';' means an empty first parameter
                        }
                        if csi.count < csi.values.len() {
                            csi.count += 1;
                        }
                    }
                    b'?' | b'>' | b'=' => csi.private = true,
                    0x20..=0x3F => {}
                    _ => {
                        self.escape = EscapeState::Ground;
                        let params = self.csi;
                        self.apply_csi(byte, &params);
                    }
                }
                return;
            }
        }

        match byte {
            0x1B => self.escape = EscapeState::Escape,

            // A newline also returns to column 0, as the console's output
            // processing (ONLCR) would.
            b'\n' => self.new_line(),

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

            // Other control characters (the bell, ...) do nothing.
            0x00..=0x1F | 0x7F => {}

            byte => {
                if self.column_position >= BUFFER_WIDTH {
                    self.new_line();
                }
                let attribute = self.attribute();
                self.buffer.chars[self.row][self.column_position].write(ScreenChar {
                    ascii_character: byte,
                    color_code: attribute,
                });
                self.column_position += 1;
            }
        }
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

    fn apply_csi(&mut self, final_byte: u8, csi: &CsiParams) {
        if csi.private {
            // ESC [ ? 25 h / l: show or hide the cursor. Other private modes
            // (alternate screen, auto-wrap, ...) are accepted and ignored.
            if csi.params().contains(&25) {
                match final_byte {
                    b'h' => self.cursor_visible = true,
                    b'l' => self.cursor_visible = false,
                    _ => {}
                }
            }
            return;
        }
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
                _ => {
                    for row in 0..BUFFER_HEIGHT {
                        self.erase_cells(row, 0, BUFFER_WIDTH);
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
        for &param in if params.is_empty() { &[0][..] } else { params } {
            match param {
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

    /// Queue a reply for the program (see `take_report`).
    fn set_report(&mut self, args: fmt::Arguments) {
        struct Buf<'a>(&'a mut [u8; 16], usize);
        impl fmt::Write for Buf<'_> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                let bytes = s.as_bytes();
                let end = (self.1 + bytes.len()).min(self.0.len());
                self.0[self.1..end].copy_from_slice(&bytes[..end - self.1]);
                self.1 = end;
                Ok(())
            }
        }
        let mut buf = Buf(&mut self.report, 0);
        let _ = fmt::write(&mut buf, args);
        self.report_len = buf.1;
    }

    fn save_cursor(&mut self) {
        self.saved = SavedCursor {
            row: self.row,
            column: self.column_position,
            color_code: self.color_code,
            bold: self.bold,
            reverse: self.reverse,
        };
    }

    fn restore_cursor(&mut self) {
        let saved = self.saved;
        self.row = saved.row;
        self.column_position = saved.column;
        self.color_code = saved.color_code;
        self.bold = saved.bold;
        self.reverse = saved.reverse;
    }

    /// ESC c: back to how the screen started, and cleared.
    fn reset(&mut self) {
        self.color_code = ColorCode::new(Color::Yellow, Color::Black);
        self.bold = false;
        self.reverse = false;
        self.cursor_visible = true;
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
        let visible = self.cursor_visible;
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
            match c {
                '\u{0}'..='\u{7f}' => self.write_byte(c as u8),
                _ => self.write_byte(0xfe),
            }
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
    /// at the bottom.
    fn scroll_up(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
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

/// A colour code with VGA's blink bit cleared (it would blink, not show a
/// bright background).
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
        },
        scroll_top: 0,
        scroll_bottom: BUFFER_HEIGHT - 1,
        report: [0; 16],
        report_len: 0,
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
pub fn take_report() -> Option<([u8; 16], usize)> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
        let len = core::mem::take(&mut writer.report_len);
        (len > 0).then_some((writer.report, len))
    })
}

pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;

    // We use interrupts::without_interrupts to avoid deadlocks.
    // If an interrupt occurred while we have the WRITER locked,
    // and the handler also tried to write to the screen, it would hang forever.
    interrupts::without_interrupts(|| {
        let mut writer = WRITER.lock();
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
