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
    column_position: usize, // which column we're currently at (0-79)
    color_code: ColorCode,  // what color we're writing in
    buffer: &'static mut Buffer, // the whiteboard we're writing on (lives at 0xb8000)
                            // 'static means this reference is valid for the entire program runtime
    escape: EscapeState,    // how far into an ANSI escape sequence we are (see below)
    csi: CsiParams,         // the parameters of that sequence so far
    bold: bool,             // ESC [ 1 m is on: colours 30-37 show as their bright versions
    cursor_enabled: bool,   // whether the hardware cursor's shape has been set up yet
}

// A small subset of the ANSI/VT100 escape sequences a real terminal
// understands, so a program can move the cursor *without* erasing what's
// under it — which backspace (0x08) here always does. The shell's in-line
// editing (disk/shell.s) is built on these:
//   ESC [ n D   cursor left n columns (default 1), stopping at column 0
//   ESC [ n C   cursor right n columns (default 1), stopping at the line's end
//   ESC [ K     erase from the cursor to the end of the line; cursor stays put
//   ESC [ 2 J   clear the whole screen (what `clear` sends)
//   ESC [ ... m set colours (SGR): 0 reset, 1 bold (bright text), 22 not
//               bold, 30-37 / 90-97 text colour, 39 default text colour,
//               40-47 background, 49 default background. Several can be
//               combined, as in ESC [ 1 ; 32 m, which `ls` uses.
// Like backspace, the cursor movements only act on the current (bottom)
// line. Any other sequence is consumed and ignored rather than printed as
// garbage.
// The state lives in the Writer, not a local, so a sequence split across
// two separate writes still parses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscapeState {
    Ground,             // not in a sequence: bytes are ordinary output
    Escape,             // just saw ESC (0x1B), expecting '['
    Csi,                // inside ESC [ ..., collecting parameters into `csi`
}

/// The parameters of the escape sequence being parsed, e.g. [1, 32] for
/// ESC [ 1 ; 32 m. A missing parameter is 0.
#[derive(Debug, Clone, Copy)]
struct CsiParams {
    values: [u16; 8],
    count: usize, // how many have been started (the last may still be growing)
}

impl CsiParams {
    const EMPTY: CsiParams = CsiParams { values: [0; 8], count: 0 };

    fn params(&self) -> &[u16] {
        &self.values[..self.count]
    }

    /// The first parameter, or 0 if there isn't one.
    fn first(&self) -> usize {
        self.params().first().copied().unwrap_or(0) as usize
    }
}

/// ANSI colour numbers (black, red, green, yellow, blue, magenta, cyan,
/// white) to the VGA palette, which orders them differently.
const ANSI_TO_VGA: [u8; 8] = [0, 4, 2, 6, 1, 5, 3, 7];
/// The colours text starts in, and goes back to on ESC [ 0 m.
const DEFAULT_FOREGROUND: u8 = Color::Yellow as u8;
const DEFAULT_BACKGROUND: u8 = Color::Black as u8;

impl Writer {
    // write_byte — write a single character to the screen
    pub fn write_byte(&mut self, byte: u8) {
        match self.escape {
            EscapeState::Ground => {}
            EscapeState::Escape => {
                self.escape = if byte == b'[' {
                    self.csi = CsiParams::EMPTY;
                    EscapeState::Csi
                } else {
                    EscapeState::Ground // not a sequence we know; drop it
                };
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
                        // Capped so a long run of digits can't overflow.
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
                    // Other parameter and intermediate bytes (like the '?'
                    // in ESC [ ? 25 l) don't change anything here.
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

            // If the byte is a newline character, move to the next line
            b'\n' => self.new_line(),

            // Carriage return: back to the start of the line, erasing
            // nothing (line editors use it to redraw the prompt).
            b'\r' => self.column_position = 0,

            // Tab: spaces up to the next multiple of 8 columns, as on a
            // terminal (`du`, `wc` and friends line columns up with tabs).
            b'\t' => {
                let next_stop = (self.column_position / 8 + 1) * 8;
                while self.column_position < next_stop.min(BUFFER_WIDTH) {
                    self.write_byte(b' ');
                }
            }

            // Backspace: step the column back and blank the cell there.
            // Only handles the current line — there's no record of how long
            // the previous line was, so backspacing past column 0 is simply
            // a no-op rather than wrapping up to the row above.
            0x08 => {
                if self.column_position > 0 {
                    self.column_position -= 1;
                    let row = BUFFER_HEIGHT - 1;
                    let col = self.column_position;
                    let blank = ScreenChar {
                        ascii_character: b' ',
                        color_code: self.color_code,
                    };
                    self.buffer.chars[row][col].write(blank);
                }
            }

            // For any other byte, write it to the screen
            byte => {
                // If we've reached the end of the line (column 80), wrap to next line
                if self.column_position >= BUFFER_WIDTH {
                    self.new_line();
                }

                // Always write to the last row (row 24).
                // new_line() shifts everything up, so the bottom row is always "current".
                let row = BUFFER_HEIGHT - 1;
                let col = self.column_position;

                let color_code = self.color_code;

                // Write the ScreenChar (character + color) to the buffer.
                // .write() is from Volatile — it ensures the compiler keeps this write.
                self.buffer.chars[row][col].write(ScreenChar {
                    ascii_character: byte,
                    color_code,
                });

                // Move the marker one step forward
                self.column_position += 1;
            }
        }
    }

    // apply_csi — act on a finished ESC [ <params> <final> sequence.
    fn apply_csi(&mut self, final_byte: u8, csi: &CsiParams) {
        let param = csi.first();
        let count = param.clamp(1, BUFFER_WIDTH); // a missing parameter means 1, as in VT100
        match final_byte {
            b'D' => self.column_position = self.column_position.saturating_sub(count),
            b'C' => self.column_position = (self.column_position + count).min(BUFFER_WIDTH),
            b'K' if param == 0 => {
                let row = BUFFER_HEIGHT - 1;
                let blank = ScreenChar {
                    ascii_character: b' ',
                    color_code: self.color_code,
                };
                for col in self.column_position..BUFFER_WIDTH {
                    self.buffer.chars[row][col].write(blank);
                }
            }
            b'J' if param == 2 => {
                for _ in 0..BUFFER_HEIGHT {
                    self.new_line();
                }
                self.column_position = 0;
            }
            b'm' => self.apply_sgr(csi.params()),
            _ => {} // unsupported sequence: swallowed, see EscapeState
        }
    }

    // apply_sgr — ESC [ ... m: change the colour of text written from now on.
    fn apply_sgr(&mut self, params: &[u16]) {
        let mut foreground = self.color_code.0 & 0x0F;
        let mut background = (self.color_code.0 >> 4) & 0x07;
        // With no parameters, ESC [ m means ESC [ 0 m.
        for &param in if params.is_empty() { &[0][..] } else { params } {
            match param {
                0 => {
                    self.bold = false;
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
                30..=37 => {
                    foreground = ANSI_TO_VGA[(param - 30) as usize] | if self.bold { 0x08 } else { 0 };
                }
                39 => foreground = DEFAULT_FOREGROUND,
                40..=47 => background = ANSI_TO_VGA[(param - 40) as usize],
                49 => background = DEFAULT_BACKGROUND,
                90..=97 => foreground = ANSI_TO_VGA[(param - 90) as usize] | 0x08,
                _ => {}
            }
        }
        self.color_code = ColorCode((background << 4) | foreground);
    }

    // update_hardware_cursor — move the blinking VGA cursor to where the next
    // character will land. Without this the cursor stays wherever the BIOS
    // left it, so there'd be no way to *see* where in-line editing is
    // happening. The CRT controller is programmed through an index port
    // (0x3D4) that selects a register and a data port (0x3D5) that sets it.
    // Port I/O doesn't depend on CR3, so this is safe from inside any
    // process's syscall, same as the VGA buffer writes themselves.
    fn update_hardware_cursor(&mut self) {
        use x86_64::instructions::port::Port;
        let mut index: Port<u8> = Port::new(0x3D4);
        let mut data: Port<u8> = Port::new(0x3D5);

        if !self.cursor_enabled {
            // Cursor shape: scanlines 14-15 of each 16-line cell, an
            // underline. Bit 5 of register 0x0A clear means "cursor visible".
            unsafe {
                index.write(0x0A);
                data.write(14);
                index.write(0x0B);
                data.write(15);
            }
            self.cursor_enabled = true;
        }

        // column_position can briefly be BUFFER_WIDTH (the line is full and
        // the next character will wrap); park the cursor on the last cell.
        let col = self.column_position.min(BUFFER_WIDTH - 1);
        let position = ((BUFFER_HEIGHT - 1) * BUFFER_WIDTH + col) as u16;
        unsafe {
            index.write(0x0F);
            data.write((position & 0xFF) as u8);
            index.write(0x0E);
            data.write((position >> 8) as u8);
        }
    }

    // write_string — write a whole string one character at a time.
    // Iterating by `char` (not `byte`) matters for non-ASCII text: a
    // multi-byte UTF-8 codepoint is one logical character and should turn
    // into a single ■ placeholder, not one placeholder per encoded byte.
    pub fn write_string(&mut self, s: &str) {
        for c in s.chars() {
            match c {
                // Only write printable ASCII characters (space=0x20 to tilde=0x7e), newlines,
                // backspace and tab. VGA hardware only understands ASCII + code page 437.
                // ESC is let through too, for the escape sequences above.
                ' '..='~' | '\n' | '\r' | '\u{8}' | '\t' | '\u{1b}' => self.write_byte(c as u8),

                // For anything outside that range (like non-ASCII characters),
                // print ■ (0xfe) as a placeholder — VGA can't display them.
                _ => self.write_byte(0xfe),
            }
        }
    }

    // new_line — scroll the screen up by one row and clear the bottom row
    fn new_line(&mut self) {
        // Go through every row starting from row 1 (skip row 0 — it scrolls off screen).
        // Copy each row's content into the row above it.
        // Result: everything moves up one row, and row 0 disappears.
        for row in 1..BUFFER_HEIGHT {
            for col in 0..BUFFER_WIDTH {
                let character = self.buffer.chars[row][col].read();
                self.buffer.chars[row - 1][col].write(character);
            }
        }

        // Clear the bottom row so it's blank and ready for new text
        self.clear_row(BUFFER_HEIGHT - 1);

        // Reset column position to start of the line
        self.column_position = 0;
    }

    // clear_row — fill an entire row with blank space characters
    fn clear_row(&mut self, row: usize) {
        // A blank cell is just a space character with the current color
        let blank = ScreenChar {
            ascii_character: b' ', // space
            color_code: self.color_code,
        };

        // Overwrite every column in the row with a blank
        for col in 0..BUFFER_WIDTH {
            self.buffer.chars[row][col].write(blank);
        }
    }
}

// ------------------------------------------------------------------
// FORMATTING SUPPORT — makes println! work
// ------------------------------------------------------------------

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

// Backspace test — writing a character then backspace should leave the
// cell blank and the cursor back where the character was, and backspacing
// at column 0 should be a harmless no-op rather than underflowing.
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
        let row = BUFFER_HEIGHT - 1;
        let screen_char = writer.buffer.chars[row][start_column].read();
        assert_eq!(screen_char.ascii_character, b' ');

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
