// ============================================================
// hid/keys.rs
// What's typed on a keyboard that describes itself (by USB, say). Its keys
// have numbers of their own. They're made into the codes of the old
// keyboards here and go the same way as those (src/task/keyboard.rs), so
// that the terminal, Ctrl+Alt+Del and /dev/input/event0 work alike for both.
//
// An old keyboard repeats a key that's held by itself. These don't, so
// there's a thread for it.
// ============================================================

use super::{usage, Usage, KEYS_PAGE, MEDIA_PAGE};
use crate::scheduler::{self, Wait};
use crate::time::uptime_nanos;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

/// An old code, and whether 0xE0 goes before it.
pub type Code = (u8, bool);

/// The codes of the keys from number 4 (A) on. 0 for those that need more
/// than one byte, or that there are none for.
const CODES: [u8; 97] = [
    0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, // A to M
    0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C, // N to Z
    0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, // 1 to 0
    0x1C, 0x01, 0x0E, 0x0F, 0x39, 0x0C, 0x0D, 0x1A, 0x1B, 0x2B, 0x2B, // Enter to backslash (two kinds)
    0x27, 0x28, 0x29, 0x33, 0x34, 0x35, 0x3A, // ; ' ` , . / Caps Lock
    0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58, // F1 to F12
    0, 0x46, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // Scroll Lock, and those below
    0x45, 0, 0x37, 0x4A, 0x4E, 0, // Num Lock / * - + Enter
    0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49, 0x52, 0x53, // 1 to 9, 0 and the point among the numbers
    0x56, // between Shift and Z
];

/// Those with 0xE0 before them.
const EXTENDED: &[(Usage, u8)] = &[
    (usage(KEYS_PAGE, 0x46), 0x37), // Print Screen
    (usage(KEYS_PAGE, 0x49), 0x52), // Insert
    (usage(KEYS_PAGE, 0x4A), 0x47), // Home
    (usage(KEYS_PAGE, 0x4B), 0x49), // Page Up
    (usage(KEYS_PAGE, 0x4C), 0x53), // Delete
    (usage(KEYS_PAGE, 0x4D), 0x4F), // End
    (usage(KEYS_PAGE, 0x4E), 0x51), // Page Down
    (usage(KEYS_PAGE, 0x4F), 0x4D), // right
    (usage(KEYS_PAGE, 0x50), 0x4B), // left
    (usage(KEYS_PAGE, 0x51), 0x50), // down
    (usage(KEYS_PAGE, 0x52), 0x48), // up
    (usage(KEYS_PAGE, 0x54), 0x35), // / among the numbers
    (usage(KEYS_PAGE, 0x58), 0x1C), // Enter among the numbers
    (usage(KEYS_PAGE, 0x65), 0x5D), // menu
    (usage(KEYS_PAGE, 0x66), 0x5E), // power
    (usage(KEYS_PAGE, 0xE3), 0x5B), // the logo's keys
    (usage(KEYS_PAGE, 0xE4), 0x1D), // Ctrl on the right
    (usage(KEYS_PAGE, 0xE6), 0x38), // Alt on the right
    (usage(KEYS_PAGE, 0xE7), 0x5C),
    (usage(1, 0x81), 0x5E), // power, sleep, wake up
    (usage(1, 0x82), 0x5F),
    (usage(1, 0x83), 0x63),
    (usage(MEDIA_PAGE, 0xB5), 0x19), // on a track, and back
    (usage(MEDIA_PAGE, 0xB6), 0x10),
    (usage(MEDIA_PAGE, 0xB7), 0x24), // stop
    (usage(MEDIA_PAGE, 0xCD), 0x22), // play or pause
    (usage(MEDIA_PAGE, 0xE2), 0x20), // no sound
    (usage(MEDIA_PAGE, 0xE9), 0x30), // louder
    (usage(MEDIA_PAGE, 0xEA), 0x2E), // quieter
    (usage(MEDIA_PAGE, 0x192), 0x21), // calculator
    (usage(MEDIA_PAGE, 0x223), 0x32), // home page
];

const PAUSE: Usage = usage(KEYS_PAGE, 0x48);
/// Ctrl, Shift and Alt on the left, and Shift on the right.
const MODIFIERS: [(Usage, u8); 4] =
    [(usage(KEYS_PAGE, 0xE0), 0x1D), (usage(KEYS_PAGE, 0xE1), 0x2A), (usage(KEYS_PAGE, 0xE2), 0x38), (usage(KEYS_PAGE, 0xE5), 0x36)];

/// The old code of a key, if there's one.
pub fn code(key: Usage) -> Option<Code> {
    if let Some(&(_, code)) = EXTENDED.iter().find(|(from, _)| *from == key) {
        return Some((code, true));
    }
    if let Some(&(_, code)) = MODIFIERS.iter().find(|(from, _)| *from == key) {
        return Some((code, false));
    }
    let index = key.checked_sub(usage(KEYS_PAGE, 4))?;
    CODES.get(index as usize).filter(|code| **code != 0).map(|&code| (code, false))
}

/// Whether holding it isn't typing it again and again.
fn is_modifier(key: Usage) -> bool {
    // (Caps, Scroll and Num Lock too.)
    (usage(KEYS_PAGE, 0xE0)..=usage(KEYS_PAGE, 0xE7)).contains(&key) || [0x39, 0x47, 0x53].contains(&key.wrapping_sub(usage(KEYS_PAGE, 0)))
}

fn send(bytes: &[u8]) {
    // All at once: the old keyboard's could come in between.
    without_interrupts(|| bytes.iter().for_each(|&byte| crate::task::keyboard::add_scancode(byte)));
}

fn send_code((code, extended): Code, down: bool) {
    let byte = if down { code } else { code | 0x80 };
    if extended { send(&[0xE0, byte]) } else { send(&[byte]) }
}

/// The key that's held, and when it's to be typed again.
static HELD: Mutex<Option<(Usage, u64)>> = Mutex::new(None);
static STARTED: AtomicBool = AtomicBool::new(false);
const CHANNEL: scheduler::Channel = 0x4E1D << 48;
/// After half a second, and then 25 times a second.
const FIRST: u64 = 500_000_000;
const NEXT: u64 = 40_000_000;

/// A key went down or up.
pub fn typed(key: Usage, down: bool) {
    if key == PAUSE {
        // (It has no release of its own.)
        if down {
            send(&[0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5]);
        }
        return;
    }
    let Some(code) = code(key) else { return };
    // (Taken first, or it could be repeated after its release.)
    let mut held = without_interrupts(|| HELD.lock().take());
    send_code(code, down);
    if down && !is_modifier(key) {
        held = Some((key, uptime_nanos() + FIRST));
    } else if !down && held.is_some_and(|(other, _)| other == key) {
        held = None;
    }
    without_interrupts(|| *HELD.lock() = held);
    if held.is_some() {
        if !STARTED.swap(true, Ordering::SeqCst) {
            scheduler::spawn(repeat);
        }
        scheduler::wake(CHANNEL);
    }
}

fn repeat() -> ! {
    scheduler::set_current_name(b"key repeat");
    loop {
        let next = without_interrupts(|| HELD.lock().map(|(_, at)| at));
        let wait = Wait::new(&[CHANNEL], next);
        let now = uptime_nanos();
        // Sent with the lock, so that it can't come after the key's release.
        let sent = without_interrupts(|| {
            let mut held = HELD.lock();
            match held.as_mut() {
                Some((key, at)) if now >= *at => {
                    *at = now + NEXT;
                    if let Some(code) = code(*key) {
                        send_code(code, true);
                    }
                    true
                }
                // (It changed since it was looked at.)
                held => held.map(|(_, at)| *at) != next,
            }
        });
        if !sent {
            wait.sleep();
        }
    }
}
