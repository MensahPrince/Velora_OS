// ============================================================
// display.rs
// The screen for a program that draws on it itself: /dev/fb0, as on Linux.
// It maps the pixels into its memory. While it has the screen, the text
// console draws nothing, but remembers what it would show.
//
// The screen, and the keyboard if it was taken from the terminal, always
// come back when the process that asked for them ends, however it ends. For
// one that hangs, Ctrl+Alt+Backspace ends it.
// ============================================================

use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::interrupts::without_interrupts;

use crate::error::Error;
use crate::scheduler::{self, Pid};
use crate::vga_buffer;

/// The process that draws on the screen itself, or 0.
static SCREEN: AtomicU64 = AtomicU64::new(0);
/// The process for which nothing typed goes to the terminal, or 0.
static KEYBOARD: AtomicU64 = AtomicU64::new(0);

/// The screen's pixels: 32 bits each, with red in bits 16 to 23 and blue in
/// 0 to 7, or the other way round.
#[derive(Clone, Copy)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    /// Bytes from one line to the next.
    pub pitch: u32,
    pub red_first: bool,
    /// Where in physical memory, on a page.
    pub address: u64,
}

impl Screen {
    pub fn bytes(&self) -> u64 {
        self.pitch as u64 * self.height as u64
    }
}

/// None in text mode, which has no pixels.
pub fn screen() -> Option<Screen> {
    vga_buffer::framebuffer().and_then(|found| found.for_programs())
}

/// Whether a program has the screen.
pub fn taken() -> bool {
    SCREEN.load(Ordering::Relaxed) != 0
}

/// The running process draws on the screen itself from now on, or (not
/// `graphics`) the console has it back. Busy if another process has it.
pub fn set_graphics(graphics: bool) -> Result<(), Error> {
    if graphics {
        if screen().is_none() {
            return Err(Error::NoSuchDevice);
        }
        take(&SCREEN)?;
        vga_buffer::set_hidden(true);
    } else if SCREEN.swap(0, Ordering::Relaxed) != 0 {
        vga_buffer::set_hidden(false);
    }
    Ok(())
}

/// Whether what's typed goes to the terminal.
pub fn terminal_typed() -> bool {
    KEYBOARD.load(Ordering::Relaxed) == 0 && !crate::input::keyboard_taken()
}

/// What's typed doesn't go to the terminal while the running process lives,
/// or does again.
pub fn set_terminal_typed(on: bool) -> Result<(), Error> {
    if on {
        KEYBOARD.store(0, Ordering::Relaxed);
        return Ok(());
    }
    take(&KEYBOARD)
}

fn take(what: &AtomicU64) -> Result<(), Error> {
    let me = scheduler::current_tgid();
    match what.compare_exchange(0, me, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => Ok(()),
        Err(holder) if holder == me => Ok(()),
        Err(_) => Err(Error::Busy),
    }
}

/// Process `pid` ended.
pub fn process_ended(pid: Pid) {
    let had = |what: &AtomicU64| what.compare_exchange(pid, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok();
    had(&KEYBOARD);
    if had(&SCREEN) {
        vga_buffer::set_hidden(false);
    }
}

/// Ctrl+Alt+Backspace: end the program that has the screen. False if none
/// does.
pub fn end_program() -> bool {
    without_interrupts(|| {
        let pid = SCREEN.load(Ordering::Relaxed);
        pid != 0 && scheduler::signal_pid(pid, crate::signal::SIGKILL, crate::signal::SigInfo::KERNEL)
    })
}
