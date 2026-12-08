// ============================================================
// tty.rs
// The console as a terminal: what sits between the keyboard and a
// program's `read` from it. Keys arrive here as bytes (from the keyboard
// task, src/task/keyboard.rs) and are handled the way Linux's terminal
// "line discipline" handles them, steered by the same termios settings
// programs read and change with `tcgetattr`/`tcsetattr`:
//
// - Canonical mode (ICANON, the default): input is collected a line at a
//   time. Backspace and Ctrl+U edit the line before any program sees it,
//   and `read` gets nothing until Enter is pressed (or Ctrl+D, which ends
//   the input). This is what makes `cat` or a plain `read()` behave.
// - Raw mode (ICANON off): every byte goes straight to the reader. Line
//   editors (BusyBox's, Velora's own shell) use this and draw the line
//   themselves.
// - ECHO: typed characters appear on screen as they're typed.
// - ISIG: Ctrl+C sends SIGINT to the foreground process group (the one
//   `tcsetpgrp` chose), which is how a running program gets stopped.
//
// There's one console, so one global terminal state.
// ============================================================

use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

// termios flag bits (Linux's values: include/uapi/asm-generic/termbits.h).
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

static TTY: Mutex<Tty> = Mutex::new(Tty {
    termios: Termios::DEFAULT,
    line: [0; LINE_CAPACITY],
    line_len: 0,
    ready: [0; READY_CAPACITY],
    ready_head: 0,
    ready_len: 0,
    eof_pending: false,
    foreground: 0,
});

/// Up to a few bytes to print, collected under the lock and printed after
/// it's released (printing takes the screen's own lock).
struct Echo {
    bytes: [u8; 8],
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
}

/// What a key press set off besides echo: a signal for the foreground
/// process group.
enum Action {
    None,
    Signal(u64, u8),
}

/// One byte of keyboard input. Called by the keyboard task as keys are
/// pressed.
pub fn input(byte: u8) {
    let mut echo = Echo { bytes: [0; 8], len: 0 };
    let action = without_interrupts(|| {
        let mut tty = TTY.lock();
        let t = tty.termios;
        let byte = if byte == b'\r' && t.iflag & ICRNL != 0 { b'\n' } else { byte };
        let echoing = t.lflag & ECHO != 0;

        if t.lflag & ISIG != 0 && (byte == t.cc[VINTR] || byte == t.cc[VQUIT]) {
            tty.line_len = 0;
            if echoing {
                echo.push(if byte == t.cc[VINTR] { b"^C\n" } else { b"^\\\n" });
            }
            let signal = if byte == t.cc[VINTR] { crate::signal::SIGINT } else { crate::signal::SIGQUIT };
            return Action::Signal(tty.foreground, signal);
        }

        if t.lflag & ICANON == 0 {
            tty.push_ready(byte);
            if echoing {
                echo.push(&[byte]);
            }
            return Action::None;
        }

        // Canonical mode: edit the line, hand it over on Enter.
        if byte == t.cc[VERASE] || byte == 0x08 {
            if tty.line_len > 0 {
                tty.line_len -= 1;
                if echoing {
                    echo.push(&[0x08]); // the screen's backspace also blanks the cell
                }
            }
        } else if byte == t.cc[VKILL] {
            if echoing {
                for _ in 0..tty.line_len.min(8) {
                    echo.push(&[0x08]);
                }
            }
            tty.line_len = 0;
        } else if byte == t.cc[VEOF] {
            if tty.line_len == 0 {
                tty.eof_pending = true;
            }
            let len = tty.line_len;
            for i in 0..len {
                let b = tty.line[i];
                tty.push_ready(b);
            }
            tty.line_len = 0;
        } else if byte == b'\n' {
            let len = tty.line_len;
            for i in 0..len {
                let b = tty.line[i];
                tty.push_ready(b);
            }
            tty.push_ready(b'\n');
            tty.line_len = 0;
            if echoing || t.lflag & 0o100 != 0 {
                echo.push(b"\n"); // ECHONL echoes newlines even without ECHO
            }
        } else if tty.line_len < LINE_CAPACITY - 1 {
            let len = tty.line_len;
            tty.line[len] = byte;
            tty.line_len += 1;
            if echoing {
                if byte < 0x20 && t.lflag & ECHOCTL != 0 && byte != b'\t' {
                    echo.push(&[b'^', byte + 0x40]);
                } else {
                    echo.push(&[byte]);
                }
            }
        }
        Action::None
    });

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
        // Raw mode with VMIN 0: don't wait.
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
    })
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
