// ============================================================
// mouse.rs
// The mouse on the keyboard controller ("PS/2"): on a laptop the touchpad,
// and the stick between the keys, which both can speak as a plain mouse
// does. Each movement is a packet of three bytes, or four with a wheel.
//
// Its interrupt (12) keeps the bytes, and a thread makes events of them
// (src/input.rs). The thread also gets the mouse going, which can take a
// second or more, while Velora goes on starting.
// ============================================================

use core::sync::atomic::{AtomicU8, Ordering};
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;
use x86_64::instructions::port::Port;

use crate::input::{self, Change, Device, EV_KEY, EV_REL};
use crate::scheduler::{self, Wait};
use crate::serial_println;

const CHANNEL: scheduler::Channel = 0x30F5 << 48;

/// The bytes that came, and when, until the thread takes them.
struct Bytes {
    bytes: [(u8, u64); 256],
    start: usize,
    count: usize,
}

static BYTES: Mutex<Bytes> = Mutex::new(Bytes { bytes: [(0, 0); 256], start: 0, count: 0 });

/// How many have come in all, up to 255.
static BYTES_SEEN: AtomicU8 = AtomicU8::new(0);

/// A byte from it. For the interrupt handlers: no heap.
pub fn add_byte(byte: u8) {
    BYTES_SEEN.store(BYTES_SEEN.load(Ordering::Relaxed).saturating_add(1), Ordering::Relaxed);
    let now = crate::time::uptime_nanos();
    without_interrupts(|| {
        let mut waiting = BYTES.lock();
        let size = waiting.bytes.len();
        if waiting.count < size {
            let at = (waiting.start + waiting.count) % size;
            waiting.bytes[at] = (byte, now);
            waiting.count += 1;
        }
    });
    scheduler::wake(CHANNEL);
}

fn take_byte() -> Option<(u8, u64)> {
    without_interrupts(|| {
        let mut waiting = BYTES.lock();
        if waiting.count == 0 {
            return None;
        }
        let byte = waiting.bytes[waiting.start];
        waiting.start = (waiting.start + 1) % waiting.bytes.len();
        waiting.count -= 1;
        Some(byte)
    })
}

/// The next byte, waiting for it until `deadline` if there is one.
fn next_byte(deadline: Option<u64>) -> Option<(u8, u64)> {
    loop {
        // Armed before looking, so a wake in between isn't lost.
        let wait = Wait::new(&[CHANNEL], deadline);
        if let Some(byte) = take_byte() {
            return Some(byte);
        }
        if deadline.is_some_and(|deadline| crate::time::uptime_nanos() >= deadline) {
            return None;
        }
        wait.sleep();
    }
}

// ------------------------------------------------------------------
// Asking it things.
// ------------------------------------------------------------------

/// The keyboard controller's settings as `keyboard::init_controller` left
/// them, or 0 if there's no controller.
static SETTINGS: AtomicU8 = AtomicU8::new(0);

/// There's a controller, with these settings.
pub fn found_controller(settings: u8) {
    SETTINGS.store(settings, Ordering::Relaxed);
}

/// Write to the controller: `value` to port `port`, once it's ready for it.
fn write(port: u16, value: u8) {
    const BUSY: u8 = 2;
    let mut status = Port::<u8>::new(0x64);
    // It's ready within microseconds, if it's there.
    (0..20_000).any(|_| unsafe { status.read() } & BUSY == 0);
    unsafe { Port::<u8>::new(port).write(value) };
}

/// Let the mouse's bytes and interrupts through.
fn open_port() {
    const ON: u8 = 0xA8;
    const WRITE_SETTINGS: u8 = 0x60;
    const INTERRUPT: u8 = 1 << 1;
    const STOPPED: u8 = 1 << 5;
    let settings = SETTINGS.load(Ordering::Relaxed);
    without_interrupts(|| {
        write(0x64, ON);
        write(0x64, WRITE_SETTINGS);
        write(0x60, settings & !STOPPED | INTERRUPT);
    });
    crate::interrupts::unmask_own_irq(12);
}

const RESET: u8 = 0xFF;
const ANSWERED: u8 = 0xFA;
const AGAIN: u8 = 0xFE;
const MILLISECOND: u64 = 1_000_000;

/// Send it `byte`. Whether it says it got that.
fn send(byte: u8) -> bool {
    const TO_MOUSE: u8 = 0xD4;
    // A touchpad may take most of a second to say that it got a reset.
    let time = if byte == RESET { 1000 } else { 300 };
    for _ in 0..3 {
        while take_byte().is_some() {}
        without_interrupts(|| {
            write(0x64, TO_MOUSE);
            write(0x60, byte);
        });
        let deadline = crate::time::uptime_nanos() + time * MILLISECOND;
        loop {
            match next_byte(Some(deadline)) {
                Some((ANSWERED, _)) => return true,
                Some((AGAIN, _)) => break,
                Some(_) => {} // the end of a movement
                None => return false,
            }
        }
    }
    false
}

/// Its next byte after an answer, which can take it `milliseconds`.
fn answer(milliseconds: u64) -> Option<u8> {
    next_byte(Some(crate::time::uptime_nanos() + milliseconds * MILLISECOND)).map(|(byte, _)| byte)
}

/// Said after a reset: it's well, and it's a mouse.
const WELL: u8 = 0xAA;
const MOUSE: u8 = 0x00;

/// Get it going from scratch. How long its packets are, if it answers.
fn start() -> Option<Packets> {
    const DEFAULTS: u8 = 0xF6;
    const KIND: u8 = 0xF2;
    const RATE: u8 = 0xF3;
    const RESOLUTION: u8 = 0xE8;
    const GO: u8 = 0xF4;

    // Firmware may have left a touchpad speaking its own language. After a
    // reset, it's a mouse.
    if !send(RESET) {
        return None;
    }
    if !(answer(4000) == Some(WELL) && answer(500) == Some(MOUSE)) && !send(DEFAULTS) {
        return None;
    }
    // One with a wheel says so only when asked for three rates in this order,
    // and one with two more buttons after three others.
    let knock = |rates: [u8; 3]| rates.into_iter().all(|rate| send(RATE) && send(rate)) && send(KIND);
    let mut kind = 0;
    if knock([200, 100, 80]) {
        kind = answer(300).unwrap_or(0);
    }
    if kind == 3 && knock([200, 200, 80]) {
        kind = answer(300).unwrap_or(3);
    }
    // 100 packets a second, 8 steps to a millimetre.
    let set = [RATE, 100, RESOLUTION, 3].into_iter().all(send);
    if !send(GO) {
        return None;
    }
    serial_println!("[mouse] a mouse{}{}", match kind {
        3 => " with a wheel",
        4 => " with a wheel and five buttons",
        _ => "",
    }, if set { "" } else { ", which keeps its own speed" });
    Some(Packets::new(kind))
}

/// The thread.
pub fn run() -> ! {
    scheduler::set_current_name(b"mouse");
    if SETTINGS.load(Ordering::Relaxed) == 0 {
        scheduler::exit_current_thread();
    }
    open_port();
    let mut packets = start().or_else(start);
    if packets.is_none() {
        // (By the settings one can tell whether the controller let it try.)
        let bytes = BYTES_SEEN.load(Ordering::Relaxed);
        serial_println!("[mouse] none on the keyboard controller ({}, settings {:02x})", match bytes {
            0 => "nothing came from there",
            _ => "something is there, but it doesn't answer as a mouse does",
        }, SETTINGS.load(Ordering::Relaxed));
    }
    loop {
        let Some((byte, at)) = next_byte(None) else { continue };
        // (Without one, it waits for one to be plugged in.)
        let state = packets.get_or_insert_with(|| Packets::new(0));
        match state.next(byte, at) {
            Some(Packet::Changes(changes, count)) => Device::Mouse.report(&changes[..count]),
            // It was plugged in just now, or lost its power, and knows
            // nothing of what it was told.
            Some(Packet::Restarted) => {
                let up = state.release();
                Device::Mouse.report(&up.0[..up.1]);
                packets = start().or_else(start);
            }
            None => {}
        }
    }
}

// ------------------------------------------------------------------
// What it says.
// ------------------------------------------------------------------

struct Packets {
    /// Its kind: 0 has three buttons, 3 a wheel too, and 4 five buttons.
    kind: u8,
    bytes: [u8; 4],
    count: usize,
    /// When the last byte came.
    at: u64,
    buttons: u8,
}

/// The most changes one packet makes: five buttons, two directions, and the
/// wheel twice.
type Changes = ([Change; 9], usize);

enum Packet {
    Changes([Change; 9], usize),
    Restarted,
}

impl Packets {
    fn new(kind: u8) -> Packets {
        Packets { kind, bytes: [0; 4], count: 0, at: 0, buttons: 0 }
    }

    fn next(&mut self, byte: u8, at: u64) -> Option<Packet> {
        // A packet's bytes come within milliseconds. If the rest of one is
        // missing, this is a new one.
        if at.saturating_sub(self.at) > 200 * MILLISECOND {
            self.count = 0;
        }
        self.at = at;
        // The first always has this bit: without it, this is from the middle.
        if self.count == 0 && byte & 0x08 == 0 {
            return None;
        }
        self.bytes[self.count] = byte;
        self.count += 1;
        if self.bytes[..self.count] == [WELL, MOUSE] {
            self.count = 0;
            return Some(Packet::Restarted);
        }
        if self.count < if self.kind == 0 { 3 } else { 4 } {
            return None;
        }
        self.count = 0;
        let (changes, count) = self.changes();
        Some(Packet::Changes(changes, count))
    }

    fn changes(&mut self) -> Changes {
        let [first, x, y, fourth] = self.bytes;
        // Nine bits each, with the top ones in the first byte. Up is more.
        let x = x as i32 - ((first as i32) << 4 & 0x100);
        let y = ((first as i32) << 3 & 0x100) - y as i32;
        let (wheel, more) = match self.kind {
            3 => (fourth as i8 as i32, 0),
            4 => (((fourth << 4) as i8 >> 4) as i32, fourth >> 4 & 3),
            _ => (0, 0),
        };
        let mut changes = self.press(first & 7 | more << 3);
        // Towards the hand is more; Linux has that as less.
        for (code, value) in [
            (input::REL_X, x),
            (input::REL_Y, y),
            (input::REL_WHEEL, -wheel),
            (input::REL_WHEEL_HI_RES, -wheel * 120),
        ] {
            if value != 0 {
                changes.0[changes.1] = (EV_REL, code, value);
                changes.1 += 1;
            }
        }
        changes
    }

    /// These buttons are down now.
    fn press(&mut self, buttons: u8) -> Changes {
        let mut changes = ([(0, 0, 0); 9], 0);
        for (bit, code) in input::BUTTONS.into_iter().enumerate() {
            if (buttons ^ self.buttons) & 1 << bit != 0 {
                changes.0[changes.1] = (EV_KEY, code, (buttons >> bit & 1) as i32);
                changes.1 += 1;
            }
        }
        self.buttons = buttons;
        changes
    }

    /// Whatever was held isn't any more.
    fn release(&mut self) -> Changes {
        self.press(0)
    }
}

#[test_case]
fn packets_from_bytes() {
    fn check(packets: &mut Packets, bytes: &[u8], at: u64, expected: &[Change]) {
        for (i, &byte) in bytes.iter().enumerate() {
            match packets.next(byte, at) {
                Some(Packet::Changes(changes, count)) => {
                    assert_eq!((i, &changes[..count]), (bytes.len() - 1, expected));
                    return;
                }
                Some(Packet::Restarted) => panic!("restarted"),
                None => {}
            }
        }
        assert!(expected.is_empty());
    }
    let mut plain = Packets::new(0);
    // Right 5 and up 3, with the left button; then left 1, down 2, without.
    check(&mut plain, &[0x09, 5, 3], 1, &[(EV_KEY, 0x110, 1), (EV_REL, 0, 5), (EV_REL, 1, -3)]);
    check(&mut plain, &[0x38, 0xFF, 0xFE], 2, &[(EV_KEY, 0x110, 0), (EV_REL, 0, -1), (EV_REL, 1, 2)]);
    // From the middle of one: found again at the next.
    check(&mut plain, &[0x03, 0x01, 0x08, 1, 0], 3, &[(EV_REL, 0, 1)]);
    // One that's never finished.
    check(&mut plain, &[0x08, 7], 4, &[]);
    check(&mut plain, &[0x08, 2, 0], 4 + 300 * MILLISECOND, &[(EV_REL, 0, 2)]);
    let mut wheel = Packets::new(3);
    check(&mut wheel, &[0x08, 0, 0, 0xFF], 1, &[(EV_REL, 8, 1), (EV_REL, 11, 120)]);
    let mut five = Packets::new(4);
    check(&mut five, &[0x08, 0, 0, 0x11], 1, &[(EV_KEY, 0x113, 1), (EV_REL, 8, -1), (EV_REL, 11, -120)]);
    assert!(five.next(0xAA, 2).is_none());
    assert!(matches!(five.next(0x00, 2), Some(Packet::Restarted)));
}
