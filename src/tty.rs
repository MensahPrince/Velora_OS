// ============================================================
// tty.rs
// The console as a terminal: what sits between the keyboard and a
// program's `read` from it. Keys arrive here as bytes (from the keyboard
// task, src/task/keyboard.rs) and are handled the way Linux's terminal
// "line discipline" handles them, steered by the same termios settings
// programs read and change with `tcgetattr`/`tcsetattr`:
//
// - Canonical mode (ICANON, the default): input is collected a line at a
//   time, and `read` gets nothing until Enter is pressed (or Ctrl+D, which
//   ends the input). Before that the line can be edited: Backspace erases
//   a character, Ctrl+U the whole line, Ctrl+W a word; Ctrl+V makes the
//   next key literal and Ctrl+R reprints the line.
// - Raw mode (ICANON off): bytes go straight to the reader once VMIN of
//   them have arrived. Line editors (BusyBox's, Velora's own shell) use
//   this and draw the line themselves.
// - ECHO: typed characters appear on screen as they're typed, control
//   characters as ^X (ECHOCTL).
// - ISIG: Ctrl+C, Ctrl+\ and Ctrl+Z send SIGINT, SIGQUIT and SIGTSTP to
//   the foreground process group (the one `tcsetpgrp` chose), throwing
//   away any input not yet read.
//
// The behaviour follows Linux's terminal line discipline (as documented
// in termios(3), and as Linux's drivers/tty/n_tty.c behaves; this is
// Velora's own implementation of it, not a port). There's one console, so
// one global terminal state.
// ============================================================

use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

// termios flag bits (Linux's values: include/uapi/asm-generic/termbits.h).
pub const INLCR: u32 = 0o100;
pub const IGNCR: u32 = 0o200;
pub const ICRNL: u32 = 0o400;
pub const IXON: u32 = 0o2000;
pub const OPOST: u32 = 0o1;
pub const ONLCR: u32 = 0o4;
pub const B38400: u32 = 0o17;
pub const CS8: u32 = 0o60;
pub const CREAD: u32 = 0o200;
pub const ISIG: u32 = 0o1;
pub const ICANON: u32 = 0o2;
pub const ECHO: u32 = 0o10;
pub const ECHOE: u32 = 0o20;
pub const ECHOK: u32 = 0o40;
pub const ECHONL: u32 = 0o100;
pub const NOFLSH: u32 = 0o200;
/// A background process writing to the terminal gets SIGTTOU.
pub const TOSTOP: u32 = 0o400;
pub const ECHOCTL: u32 = 0o1000;
pub const ECHOKE: u32 = 0o4000;
pub const IEXTEN: u32 = 0o100000;

// Indexes into c_cc.
const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VTIME: usize = 5;
const VMIN: usize = 6;
const VSTART: usize = 8;
const VSTOP: usize = 9;
const VSUSP: usize = 10;
const VREPRINT: usize = 12;
const VDISCARD: usize = 13;
const VWERASE: usize = 14;
const VLNEXT: usize = 15;
const NCCS: usize = 19;

/// The kernel's `struct termios`, as `TCGETS`/`TCSETS` transfer it: four
/// flag words, a line-discipline number, and the control characters. 36
/// bytes.
#[derive(Clone, Copy)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub line: u8,
    pub cc: [u8; NCCS],
}

pub const TERMIOS_SIZE: usize = 36;

impl Termios {
    /// What a fresh Linux console starts with (what `stty sane` gives).
    const DEFAULT: Termios = {
        let mut cc = [0u8; NCCS];
        cc[VINTR] = 0x03; // Ctrl+C
        cc[VQUIT] = 0x1C; // Ctrl+\
        cc[VERASE] = 0x7F;
        cc[VKILL] = 0x15; // Ctrl+U
        cc[VEOF] = 0x04; // Ctrl+D
        cc[VTIME] = 0;
        cc[VMIN] = 1;
        cc[VSTART] = 0x11;
        cc[VSTOP] = 0x13;
        cc[VSUSP] = 0x1A;
        cc[VREPRINT] = 0x12;
        cc[VDISCARD] = 0x0F;
        cc[VWERASE] = 0x17;
        cc[VLNEXT] = 0x16;
        Termios {
            iflag: ICRNL | IXON,
            oflag: OPOST | ONLCR,
            cflag: B38400 | CS8 | CREAD,
            lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            cc,
        }
    };

    pub fn to_bytes(&self) -> [u8; TERMIOS_SIZE] {
        let mut out = [0u8; TERMIOS_SIZE];
        out[0..4].copy_from_slice(&self.iflag.to_le_bytes());
        out[4..8].copy_from_slice(&self.oflag.to_le_bytes());
        out[8..12].copy_from_slice(&self.cflag.to_le_bytes());
        out[12..16].copy_from_slice(&self.lflag.to_le_bytes());
        out[16] = self.line;
        out[17..17 + NCCS].copy_from_slice(&self.cc);
        out
    }

    pub fn from_bytes(bytes: &[u8; TERMIOS_SIZE]) -> Termios {
        let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let mut cc = [0u8; NCCS];
        cc.copy_from_slice(&bytes[17..17 + NCCS]);
        Termios { iflag: word(0), oflag: word(4), cflag: word(8), lflag: word(12), line: bytes[16], cc }
    }
}

const LINE_CAPACITY: usize = 256;
const READY_CAPACITY: usize = 1024;

struct Tty {
    termios: Termios,
    /// The line being typed, in canonical mode: not readable until Enter.
    line: [u8; LINE_CAPACITY],
    line_len: usize,
    /// The screen column the line started at, for working out how wide a
    /// tab in it is when erasing it.
    line_column: usize,
    /// Ctrl+V was just typed: the next byte goes in as-is.
    literal_next: bool,
    /// Bytes ready for `read`, oldest first (a ring buffer).
    ready: [u8; READY_CAPACITY],
    ready_head: usize,
    ready_len: usize,
    /// Ctrl+D on an empty line: the next `read` that finds nothing returns
    /// 0 (end of input) once.
    eof_pending: bool,
    /// The foreground process group (`tcsetpgrp`); 0 if none set yet.
    foreground: u64,
}

impl Tty {
    fn push_ready(&mut self, byte: u8) {
        if self.ready_len == READY_CAPACITY {
            return; // full: drop the byte rather than overwrite unread ones
        }
        let index = (self.ready_head + self.ready_len) % READY_CAPACITY;
        self.ready[index] = byte;
        self.ready_len += 1;
    }

    fn pop_ready(&mut self) -> Option<u8> {
        if self.ready_len == 0 {
            return None;
        }
        let byte = self.ready[self.ready_head];
        self.ready_head = (self.ready_head + 1) % READY_CAPACITY;
        self.ready_len -= 1;
        Some(byte)
    }
}

impl Tty {
    const fn new() -> Tty {
        Tty {
            termios: Termios::DEFAULT,
            line: [0; LINE_CAPACITY],
            line_len: 0,
            line_column: 0,
            literal_next: false,
            ready: [0; READY_CAPACITY],
            ready_head: 0,
            ready_len: 0,
            eof_pending: false,
            foreground: 0,
        }
    }
}

static TTY: Mutex<Tty> = Mutex::new(Tty::new());

/// Bytes to print, collected under the lock and printed after it's
/// released (printing takes the screen's own lock). Big enough to erase or
/// reprint a whole line.
struct Echo {
    bytes: [u8; 4 * LINE_CAPACITY],
    len: usize,
}

impl Echo {
    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.len < self.bytes.len() {
                self.bytes[self.len] = byte;
                self.len += 1;
            }
        }
    }

    /// Echo one input byte the way a terminal shows it: with ECHOCTL,
    /// control characters (other than tab and newline) as ^X, and DEL as
    /// ^?.
    fn char(&mut self, termios: &Termios, byte: u8) {
        if termios.lflag & ECHOCTL != 0 && is_control(byte) && byte != b'\t' && byte != b'\n' {
            self.push(&[b'^', byte ^ 0x40]);
        } else {
            self.push(&[byte]);
        }
    }
}

fn is_control(byte: u8) -> bool {
    byte < 0x20 || byte == 0x7F
}

/// How many screen columns `byte` takes when echoed at `column`.
fn echo_width(termios: &Termios, byte: u8, column: usize) -> usize {
    if byte == b'\t' {
        8 - column % 8
    } else if is_control(byte) && termios.lflag & ECHOCTL != 0 {
        2
    } else {
        1
    }
}

/// What a key press set off besides echo: a signal for the foreground
/// process group.
enum Action {
    None,
    Signal(u64, u8),
}

impl Tty {
    /// The screen column just after the first `count` bytes of the line.
    fn column_after(&self, count: usize) -> usize {
        let t = &self.termios;
        self.line[..count].iter().fold(self.line_column, |column, &b| column + echo_width(t, b, column))
    }

    /// Erase the last character of the line, on screen too if echoing.
    fn erase_last(&mut self, echo: &mut Echo) {
        let Some(last) = self.line_len.checked_sub(1) else { return };
        let t = self.termios;
        if t.lflag & ECHO != 0 {
            if t.lflag & ECHOE == 0 {
                echo.char(&t, t.cc[VERASE]); // show the erase character instead
            } else {
                let cells = self.column_after(self.line_len) - self.column_after(last);
                for _ in 0..cells {
                    echo.push(if self.line[last] == b'\t' { b"\x08" } else { b"\x08 \x08" });
                }
            }
        }
        self.line_len = last;
    }

    /// Ctrl+W: erase back to the start of the previous word (letters,
    /// digits and underscores), along with whatever follows it.
    fn erase_word(&mut self, echo: &mut Echo) {
        let mut seen_word = false;
        while let Some(&last) = self.line[..self.line_len].last() {
            let in_word = last.is_ascii_alphanumeric() || last == b'_';
            if in_word {
                seen_word = true;
            } else if seen_word {
                break;
            }
            self.erase_last(echo);
        }
    }

    /// Ctrl+U: throw away the whole line. Erased from the screen character
    /// by character with ECHOK, ECHOKE and ECHOE all on (the default);
    /// otherwise the kill character is shown, then a newline if ECHOK.
    fn kill_line(&mut self, echo: &mut Echo) {
        let t = self.termios;
        if self.line_len == 0 {
            return;
        }
        let visual = ECHO | ECHOK | ECHOKE | ECHOE;
        if t.lflag & visual == visual {
            while self.line_len > 0 {
                self.erase_last(echo);
            }
            return;
        }
        self.line_len = 0;
        if t.lflag & ECHO != 0 {
            echo.char(&t, t.cc[VKILL]);
            if t.lflag & ECHOK != 0 {
                echo.push(b"\n");
            }
        }
    }

    /// Hand the line over to readers, optionally followed by `terminator`.
    fn commit_line(&mut self, terminator: Option<u8>) {
        for i in 0..self.line_len {
            let byte = self.line[i];
            self.push_ready(byte);
        }
        if let Some(byte) = terminator {
            self.push_ready(byte);
        }
        self.line_len = 0;
    }

    /// Throw away everything typed and not yet read.
    fn flush(&mut self) {
        self.line_len = 0;
        self.ready_len = 0;
        self.eof_pending = false;
        self.literal_next = false;
    }

    /// The byte as it enters the line discipline, after the input
    /// translations: `None` if it's to be ignored.
    fn translate(&self, byte: u8) -> Option<u8> {
        let iflag = self.termios.iflag;
        match byte {
            b'\r' if iflag & IGNCR != 0 => None,
            b'\r' if iflag & ICRNL != 0 => Some(b'\n'),
            b'\n' if iflag & INLCR != 0 => Some(b'\r'),
            _ => Some(byte),
        }
    }

    /// Handle one byte of input.
    fn receive(&mut self, byte: u8, column: usize, echo: &mut Echo) -> Action {
        let t = self.termios;
        let Some(byte) = self.translate(byte) else { return Action::None };
        let echoing = t.lflag & ECHO != 0;
        let canonical = t.lflag & ICANON != 0;

        if self.literal_next {
            self.literal_next = false;
            if echoing && t.lflag & ECHOCTL != 0 {
                echo.push(b"\x08"); // the ^ shown for Ctrl+V goes
            }
            return self.add(byte, column, echo);
        }

        if t.lflag & ISIG != 0 {
            let signal = if byte == t.cc[VINTR] {
                Some(crate::signal::SIGINT)
            } else if byte == t.cc[VQUIT] {
                Some(crate::signal::SIGQUIT)
            } else if byte == t.cc[VSUSP] {
                Some(crate::signal::SIGTSTP)
            } else {
                None
            };
            if let Some(signal) = signal {
                if t.lflag & NOFLSH == 0 {
                    self.flush();
                }
                if echoing {
                    echo.char(&t, byte);
                }
                return Action::Signal(self.foreground, signal);
            }
        }

        if !canonical {
            return self.add(byte, column, echo);
        }

        let extended = t.lflag & IEXTEN != 0;
        if byte == t.cc[VERASE] {
            self.erase_last(echo);
        } else if byte == t.cc[VWERASE] && extended {
            self.erase_word(echo);
        } else if byte == t.cc[VKILL] {
            self.kill_line(echo);
        } else if byte == t.cc[VLNEXT] && extended {
            self.literal_next = true;
            if echoing && t.lflag & ECHOCTL != 0 {
                echo.push(b"^");
            }
        } else if byte == t.cc[VREPRINT] && extended && echoing {
            echo.char(&t, byte);
            echo.push(b"\n");
            self.line_column = 0;
            for i in 0..self.line_len {
                echo.char(&t, self.line[i]);
            }
        } else if byte == b'\n' {
            if echoing || t.lflag & ECHONL != 0 {
                echo.push(b"\n");
            }
            self.commit_line(Some(b'\n'));
        } else if byte == t.cc[VEOF] {
            // Ends the line without adding anything; on an empty line, the
            // reader gets end-of-file.
            if self.line_len == 0 {
                self.eof_pending = true;
            }
            self.commit_line(None);
        } else {
            return self.add(byte, column, echo);
        }
        Action::None
    }

    /// An ordinary byte: onto the line (canonical) or straight to readers
    /// (raw), echoed if ECHO is on.
    fn add(&mut self, byte: u8, column: usize, echo: &mut Echo) -> Action {
        let t = self.termios;
        if t.lflag & ICANON == 0 {
            self.push_ready(byte);
        } else {
            if self.line_len >= LINE_CAPACITY - 1 {
                return Action::None; // full: drop it, as Linux does
            }
            if self.line_len == 0 {
                self.line_column = column;
            }
            self.line[self.line_len] = byte;
            self.line_len += 1;
        }
        if t.lflag & ECHO != 0 {
            echo.char(&t, byte);
        }
        Action::None
    }
}

/// One byte of keyboard input. Called by the keyboard task as keys are
/// pressed.
pub fn input(byte: u8) {
    let column = crate::vga_buffer::cursor_column();
    let mut echo = Echo { bytes: [0; 4 * LINE_CAPACITY], len: 0 };
    let action = without_interrupts(|| TTY.lock().receive(byte, column, &mut echo));
    crate::scheduler::wake(crate::scheduler::tty_channel());
    if echo.len > 0 {
        print_raw(&echo.bytes[..echo.len]);
    }
    if let Action::Signal(group, signal) = action {
        crate::signal::send_to_group(group, signal);
    }
}

fn print_raw(bytes: &[u8]) {
    for chunk in bytes.utf8_chunks() {
        crate::print!("{}", chunk.valid());
    }
}

/// Read from the terminal into `buf`, without blocking. `None` means
/// nothing is ready yet and the caller should wait and try again; `Some(0)`
/// means end of input (Ctrl+D). In canonical mode at most one line is
/// returned per call, as on Linux.
pub fn read(buf: &mut [u8]) -> Option<usize> {
    if buf.is_empty() {
        return Some(0);
    }
    without_interrupts(|| {
        let mut tty = TTY.lock();
        let canonical = tty.termios.lflag & ICANON != 0;
        // Raw mode waits until VMIN bytes (or as many as fit) are ready.
        let minimum = (tty.termios.cc[VMIN] as usize).min(buf.len());
        if !canonical && minimum > 0 && tty.ready_len < minimum {
            return None;
        }
        let mut count = 0;
        while count < buf.len() {
            let Some(byte) = tty.pop_ready() else { break };
            buf[count] = byte;
            count += 1;
            if canonical && byte == b'\n' {
                break;
            }
        }
        if count > 0 {
            return Some(count);
        }
        if tty.eof_pending {
            tty.eof_pending = false;
            return Some(0);
        }
        // Raw mode with VMIN 0: don't wait (VTIME's timed wait isn't
        // supported; such a read returns at once).
        if !canonical && tty.termios.cc[VMIN] == 0 {
            return Some(0);
        }
        None
    })
}

/// Whether a `read` would return something right now.
pub fn readable() -> bool {
    without_interrupts(|| {
        let tty = TTY.lock();
        tty.ready_len > 0 || tty.eof_pending
    })
}

pub fn get_termios() -> Termios {
    without_interrupts(|| TTY.lock().termios)
}

/// `tcsetattr`. Leaving canonical mode hands over whatever was typed of
/// the current line, as Linux does.
pub fn set_termios(termios: Termios) {
    without_interrupts(|| {
        let mut tty = TTY.lock();
        let was_canonical = tty.termios.lflag & ICANON != 0;
        tty.termios = termios;
        if was_canonical && termios.lflag & ICANON == 0 {
            let len = tty.line_len;
            for i in 0..len {
                let b = tty.line[i];
                tty.push_ready(b);
            }
            tty.line_len = 0;
        }
    });
    // Leaving canonical mode can make a half-typed line, or VMIN, ready.
    crate::scheduler::wake(crate::scheduler::tty_channel());
}

/// Velora's own `set_echo` syscall, for its shell (disk/shell.s): off means
/// raw mode with no echo and no signals, the shell draws its own line; on
/// means the standard cooked mode, for the programs it runs.
pub fn set_velora_echo(enabled: bool) {
    let mut termios = Termios::DEFAULT;
    if !enabled {
        termios.lflag &= !(ICANON | ECHO | ISIG);
    }
    set_termios(termios);
}

/// The foreground process group (`tcgetpgrp`); 0 if none has been set.
pub fn foreground_group() -> u64 {
    without_interrupts(|| TTY.lock().foreground)
}

/// `tcsetpgrp`: Ctrl+C goes to this group from now on.
pub fn set_foreground_group(group: u64) {
    without_interrupts(|| TTY.lock().foreground = group)
}

/// Throw away anything typed but not yet read (`tcflush`).
pub fn flush_input() {
    without_interrupts(|| {
        let mut tty = TTY.lock();
        tty.ready_len = 0;
        tty.line_len = 0;
        tty.eof_pending = false;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // No heap in the library's test kernel, so fixed buffers throughout.

    /// Feed `input` to `tty` (with its line starting at `column`),
    /// returning everything echoed.
    fn feed(tty: &mut Tty, input: &[u8], column: usize) -> Echo {
        let mut echo = Echo { bytes: [0; 4 * LINE_CAPACITY], len: 0 };
        for &byte in input {
            tty.receive(byte, column, &mut echo);
        }
        echo
    }

    impl Echo {
        fn as_slice(&self) -> &[u8] {
            &self.bytes[..self.len]
        }
    }

    /// Everything ready to read, drained.
    fn ready(tty: &mut Tty) -> ([u8; 64], usize) {
        let mut out = [0u8; 64];
        let mut len = 0;
        while let Some(byte) = tty.pop_ready() {
            out[len] = byte;
            len += 1;
        }
        (out, len)
    }

    #[test_case]
    fn erase_and_enter() {
        let mut tty = Tty::new();
        let echo = feed(&mut tty, b"ab\x7fc\r", 0);
        let (out, len) = ready(&mut tty);
        assert_eq!(&out[..len], b"ac\n");
        assert_eq!(echo.as_slice(), b"ab\x08 \x08c\n");
    }

    #[test_case]
    fn word_and_line_kill() {
        let mut tty = Tty::new();
        feed(&mut tty, b"foo bar_1 ", 0);
        feed(&mut tty, &[0x17], 0); // Ctrl+W: erases "bar_1 "
        assert_eq!(&tty.line[..tty.line_len], b"foo ");
        feed(&mut tty, b"a much longer line than eight", 0);
        let echo = feed(&mut tty, &[0x15], 0); // Ctrl+U: all of it, on screen too
        assert_eq!(tty.line_len, 0);
        assert_eq!(echo.len, 3 * (4 + 29));
    }

    #[test_case]
    fn control_characters_echo_and_erase_as_two_cells() {
        let mut tty = Tty::new();
        let echo = feed(&mut tty, &[0x01, 0x7F], 0);
        assert_eq!(echo.as_slice(), b"^A\x08 \x08\x08 \x08");
        assert_eq!(tty.line_len, 0);
    }

    #[test_case]
    fn tab_erases_back_to_where_it_started() {
        let mut tty = Tty::new();
        feed(&mut tty, b"a\t", 2); // 'a' at column 2, tab to column 8
        let echo = feed(&mut tty, &[0x7F], 2);
        assert_eq!(echo.as_slice(), b"\x08\x08\x08\x08\x08");
    }

    #[test_case]
    fn interrupt_flushes_input_and_echoes_caret_c() {
        let mut tty = Tty::new();
        tty.foreground = 42;
        feed(&mut tty, b"ready\r", 0);
        feed(&mut tty, b"half", 0);
        let mut echo = Echo { bytes: [0; 4 * LINE_CAPACITY], len: 0 };
        let action = tty.receive(0x03, 0, &mut echo);
        assert!(matches!(action, Action::Signal(42, crate::signal::SIGINT)));
        assert_eq!(&echo.bytes[..echo.len], b"^C");
        assert_eq!(tty.line_len, 0);
        assert_eq!(tty.ready_len, 0);
    }

    #[test_case]
    fn literal_next_keeps_a_special_character() {
        let mut tty = Tty::new();
        feed(&mut tty, &[0x16, 0x03, b'\r'], 0); // Ctrl+V Ctrl+C Enter
        let (out, len) = ready(&mut tty);
        assert_eq!(&out[..len], &[0x03, b'\n']);
    }

    #[test_case]
    fn raw_mode_waits_for_vmin_bytes() {
        let mut tty = Tty::new();
        tty.termios.lflag &= !(ICANON | ECHO);
        tty.termios.cc[VMIN] = 2;
        feed(&mut tty, b"x", 0);
        assert_eq!(tty.ready_len, 1);
        // `read` would wait: fewer than VMIN ready. (Checked through the
        // same rule `read` applies.)
        let minimum = (tty.termios.cc[VMIN] as usize).min(16);
        assert!(tty.ready_len < minimum);
        feed(&mut tty, b"y", 0);
        assert!(tty.ready_len >= minimum);
    }
}
