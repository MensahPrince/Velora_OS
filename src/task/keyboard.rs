// ============================================================
// task/keyboard.rs
// Async keyboard input.
//
// The keyboard interrupt handler (src/interrupts.rs) used to decode the
// scancode and call `print!` right there in interrupt context — meaning
// every keystroke did keyboard-layout decoding and a VGA write with
// interrupts disabled. Here the ISR only pushes the raw scancode onto a
// lock-free queue and wakes whoever is waiting; decoding and printing move
// into `print_keypresses`, an ordinary async task the executor polls like
// any other.
// ============================================================

use conquer_once::spin::OnceCell;
use core::{
    pin::Pin,
    task::{Context, Poll},
};
use crossbeam_queue::ArrayQueue;
use futures_util::{
    stream::{Stream, StreamExt},
    task::AtomicWaker,
};
use pc_keyboard::{DecodedKey, HandleControl, KeyCode, KeyState, Keyboard, ScancodeSet1, layouts};

/// Scancodes queued up by the interrupt handler, waiting to be decoded by
/// `print_keypresses`. Bounded so a burst of keystrokes can't grow memory
/// use without limit; if it fills up, further keystrokes are dropped rather
/// than blocking the interrupt handler.
static SCANCODE_QUEUE: OnceCell<ArrayQueue<u8>> = OnceCell::uninit();
static WAKER: AtomicWaker = AtomicWaker::new();

// Decoded keys don't queue up here any more: each one goes straight to
// the terminal (src/tty.rs), which echoes it, handles line editing and
// Ctrl+C, and holds it until a program reads it.

/// Called by the keyboard interrupt handler with the raw scancode byte read
/// from port 0x60. Must never block, allocate on the heap, or panic — it
/// runs with interrupts disabled inside the ISR.
pub(crate) fn add_scancode(scancode: u8) {
    if let Ok(queue) = SCANCODE_QUEUE.try_get() {
        if queue.push(scancode).is_err() {
            crate::println!("WARNING: scancode queue full; dropping keyboard input");
        } else {
            WAKER.wake();
        }
    } else {
        crate::println!("WARNING: scancode queue uninitialized");
    }
}

/// Create the scancode queue. Must be called once, before interrupts are
/// enabled (i.e. before `velora_os::init()`), so the keyboard ISR never
/// fires against an uninitialized queue and silently drops a keystroke.
pub fn init_queue() {
    SCANCODE_QUEUE
        .try_init_once(|| ArrayQueue::new(100))
        .expect("keyboard::init_queue should only be called once");
}

/// Set up the keyboard controller (the 8042, or what imitates one): the
/// keyboard on, with interrupts, and its codes translated to the older set
/// this decodes. A BIOS leaves it like that; UEFI firmware needn't, and may
/// leave a byte in it that would keep the next interrupt from ever coming.
/// The mouse stays off until src/mouse.rs gets it going. Called before
/// interrupts are enabled.
pub fn init_controller() {
    use x86_64::instructions::port::Port;
    const FULL: u8 = 1; // there's a byte to read
    const BUSY: u8 = 2; // it hasn't taken the last one written
    const READ_CONFIG: u8 = 0x20;
    const WRITE_CONFIG: u8 = 0x60;
    const MOUSE_OFF: u8 = 0xA7;
    const KEYBOARD_OFF: u8 = 0xAD;
    const KEYBOARD_ON: u8 = 0xAE;
    /// In the configuration: interrupts for the keyboard and the mouse,
    /// each one's clock stopped, and translation.
    const INTERRUPT: u8 = 1;
    const MOUSE_INTERRUPT: u8 = 1 << 1;
    const STOPPED: u8 = 1 << 4;
    const MOUSE_STOPPED: u8 = 1 << 5;
    const TRANSLATE: u8 = 1 << 6;
    /// To the keyboard itself: start sending keys. It answers 0xFA.
    const START: u8 = 0xF4;

    let (mut data, mut control) = (Port::<u8>::new(0x60), Port::<u8>::new(0x64));
    // Every wait has an end, of a tenth of a second or so (reading a port
    // takes about a microsecond), in case nothing answers.
    let mut wait = |bit: u8, set: bool| (0..100_000).any(|_| (unsafe { control.read() } & bit != 0) == set);
    let mut command = Port::<u8>::new(0x64);
    let mut status = Port::<u8>::new(0x64);
    unsafe {
        if status.read() == 0xFF {
            crate::serial_println!("[kbd]   no keyboard controller");
            return;
        }
        for off in [KEYBOARD_OFF, MOUSE_OFF] {
            wait(BUSY, false);
            command.write(off);
        }
        wait(BUSY, false);
        // Whatever was waiting: it holds 16 bytes at most.
        for _ in 0..32 {
            if status.read() & FULL == 0 {
                break;
            }
            data.read();
        }
        command.write(READ_CONFIG);
        if !wait(FULL, true) {
            crate::serial_println!("[kbd]   the keyboard controller doesn't answer");
            return;
        }
        let config = data.read();
        wait(BUSY, false);
        command.write(WRITE_CONFIG);
        wait(BUSY, false);
        let settings = config & !(MOUSE_INTERRUPT | STOPPED) | INTERRUPT | MOUSE_STOPPED | TRANSLATE;
        data.write(settings);
        crate::mouse::found_controller(settings);
        wait(BUSY, false);
        command.write(KEYBOARD_ON);
        wait(BUSY, false);
        data.write(START);
        let answered = wait(FULL, true) && data.read() == 0xFA;
        crate::serial_println!("[kbd]   the controller is set up, and a keyboard {}", if answered { "answers" } else { "doesn't answer" });
    }
}

pub struct ScancodeStream {
    _private: (),
}

impl ScancodeStream {
    pub fn new() -> Self {
        debug_assert!(
            SCANCODE_QUEUE.is_initialized(),
            "keyboard::init_queue() must be called before ScancodeStream::new()"
        );
        ScancodeStream { _private: () }
    }
}

impl Stream for ScancodeStream {
    type Item = u8;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<u8>> {
        let queue = SCANCODE_QUEUE
            .try_get()
            .expect("scancode queue not initialized");

        // Fast path: a scancode is already waiting, no need to register a
        // waker at all.
        if let Some(scancode) = queue.pop() {
            return Poll::Ready(Some(scancode));
        }

        WAKER.register(cx.waker());
        match queue.pop() {
            Some(scancode) => {
                WAKER.take();
                Poll::Ready(Some(scancode))
            }
            None => Poll::Pending,
        }
    }
}

/// Decodes queued scancodes into key events and prints resolved characters,
/// forever. Spawn this once as a `Task` in the executor.
pub async fn print_keypresses() {
    let mut scancodes = ScancodeStream::new();
    let mut keyboard = Keyboard::new(ScancodeSet1::new(), layouts::Us104Key, HandleControl::MapLettersToUnicode);

    // Shift for the backslash workaround below; Ctrl and Alt for
    // Ctrl+Alt+Del.
    let (mut shift_down, mut ctrl_down, mut alt_down) = (false, false, false);
    let mut keys = crate::input::Keys::default();
    while let Some(scancode) = scancodes.next().await {
        keys.report(scancode); // for programs that want them as they are
        if let Ok(Some(key_event)) = keyboard.add_byte(scancode) {
            let down = key_event.state != KeyState::Up;
            match key_event.code {
                KeyCode::LShift | KeyCode::RShift => shift_down = down,
                KeyCode::LControl | KeyCode::RControl | KeyCode::RControl2 => ctrl_down = down,
                KeyCode::LAlt | KeyCode::RAltGr | KeyCode::RAlt2 => alt_down = down,
                _ => {}
            }
            let code = key_event.code;
            // For a program that has the screen and hangs, as X has it.
            if down && ctrl_down && alt_down && code == KeyCode::Backspace && crate::display::end_program() {
                continue;
            }
            if !crate::display::terminal_typed() {
                if down && ctrl_down && alt_down && code == KeyCode::Delete {
                    crate::power::ctrl_alt_del();
                }
                keyboard.process_keyevent(key_event); // Shift and Caps Lock still count
                continue;
            }
            // Shift+PageUp and Shift+PageDown look back through what
            // scrolled off the top of the screen, as on the Linux console;
            // the program reading the terminal doesn't see them. Any other
            // key goes back to the live screen first.
            if down && shift_down && matches!(code, KeyCode::PageUp | KeyCode::PageDown) {
                if code == KeyCode::PageUp {
                    crate::vga_buffer::scroll_back();
                } else {
                    crate::vga_buffer::scroll_forward();
                }
                continue;
            }
            let modifier = matches!(
                code,
                KeyCode::LShift | KeyCode::RShift | KeyCode::LControl | KeyCode::RControl | KeyCode::RControl2
                    | KeyCode::LAlt | KeyCode::RAltGr | KeyCode::RAlt2 | KeyCode::CapsLock | KeyCode::NumpadLock
            );
            if down && !modifier {
                crate::vga_buffer::scroll_to_live();
            }
            if let Some(key) = keyboard.process_keyevent(key_event) {
                match key {
                    DecodedKey::Unicode(character) => {
                        // Echo, line editing and Ctrl+C are the terminal's
                        // job (src/tty.rs). The bytes sent are the Linux
                        // console's: Backspace is DEL (0x7F), Enter is a
                        // carriage return (the terminal's ICRNL turns it
                        // into a newline), and Delete is ESC [ 3 ~.
                        // pc-keyboard decodes those three differently
                        // (0x08, '\n', 0x7F), so they're picked out by key.
                        match code {
                            KeyCode::Backspace => crate::tty::input(0x7F),
                            KeyCode::Return | KeyCode::NumpadEnter => crate::tty::input(b'\r'),
                            // Restart, through init (src/power.rs).
                            KeyCode::Delete if ctrl_down && alt_down => crate::power::ctrl_alt_del(),
                            KeyCode::Delete => {
                                for &byte in b"\x1b[3~" {
                                    crate::tty::input(byte);
                                }
                            }
                            // Only ASCII fits in a byte; anything else is
                            // dropped.
                            _ if character.is_ascii() => crate::tty::input(character as u8),
                            _ => {}
                        }
                    }
                    // `Keyboard::process_keyevent` (pc_keyboard) reports a
                    // `RawKey` event on every Shift/Ctrl/CapsLock/NumLock/
                    // AltGr *press* purely so it can update its internal
                    // `Modifiers` state — that state already lands in the
                    // *next* key's decoded case/symbol (see
                    // `Modifiers::is_shifted`/`is_caps`), so these carry no
                    // printable content of their own. Left unfiltered,
                    // holding Shift to type a capital letter would print
                    // e.g. "LShiftH" instead of "H". Genuinely raw keys
                    // with no other representation (arrows, function keys)
                    // still print their debug form below.
                    DecodedKey::RawKey(
                        KeyCode::LShift
                        | KeyCode::RShift
                        | KeyCode::LControl
                        | KeyCode::RControl
                        | KeyCode::CapsLock
                        | KeyCode::NumpadLock
                        | KeyCode::RAltGr
                        | KeyCode::RControl2,
                    ) => {}
                    // Arrows, Home/End/PageUp/PageDown/Insert, and the
                    // function keys have no `char` representation — pc_keyboard
                    // hands them back as a bare `KeyCode` rather than
                    // guessing at one. A real terminal doesn't invent a
                    // glyph for these either: it forwards the classic
                    // ANSI/VT220 byte sequence a reading program (a line
                    // editor with history, say) can recognize, and draws
                    // nothing itself. `ansi_escape_sequence` below is that
                    // same table; unmapped keys (Alt, Win, media keys, ...)
                    // are silently dropped rather than debug-printed, same
                    // reasoning as the modifier-key arm above.
                    // pc-keyboard 0.7.0 decodes the backslash key (scancode
                    // 0x2B) as Oem7, but its US layout only maps Oem5 to
                    // '\\' and '|', so the key would otherwise vanish.
                    DecodedKey::RawKey(KeyCode::Oem7) => {
                        crate::tty::input(if shift_down { b'|' } else { b'\\' });
                    }
                    DecodedKey::RawKey(key) => {
                        if let Some(sequence) = ansi_escape_sequence(key) {
                            for &byte in sequence {
                                crate::tty::input(byte);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The classic ANSI/VT220 `ESC [ ... ` byte sequence a terminal sends for a
/// non-character key, for keys `sys_read` callers might reasonably want to
/// react to. `None` for anything without a widely-recognized sequence (Alt,
/// Win, media keys, ...) — those are dropped rather than guessed at.
fn ansi_escape_sequence(key: KeyCode) -> Option<&'static [u8]> {
    match key {
        KeyCode::ArrowUp => Some(b"\x1b[A"),
        KeyCode::ArrowDown => Some(b"\x1b[B"),
        KeyCode::ArrowRight => Some(b"\x1b[C"),
        KeyCode::ArrowLeft => Some(b"\x1b[D"),
        KeyCode::Home => Some(b"\x1b[1~"),
        KeyCode::Insert => Some(b"\x1b[2~"),
        KeyCode::End => Some(b"\x1b[4~"),
        KeyCode::PageUp => Some(b"\x1b[5~"),
        KeyCode::PageDown => Some(b"\x1b[6~"),
        KeyCode::F1 => Some(b"\x1b[[A"),
        KeyCode::F2 => Some(b"\x1b[[B"),
        KeyCode::F3 => Some(b"\x1b[[C"),
        KeyCode::F4 => Some(b"\x1b[[D"),
        KeyCode::F5 => Some(b"\x1b[[E"),
        KeyCode::F6 => Some(b"\x1b[17~"),
        KeyCode::F7 => Some(b"\x1b[18~"),
        KeyCode::F8 => Some(b"\x1b[19~"),
        KeyCode::F9 => Some(b"\x1b[20~"),
        KeyCode::F10 => Some(b"\x1b[21~"),
        KeyCode::F11 => Some(b"\x1b[23~"),
        KeyCode::F12 => Some(b"\x1b[24~"),
        _ => None,
    }
}
