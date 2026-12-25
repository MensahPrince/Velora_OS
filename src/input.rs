// ============================================================
// input.rs
// The keyboard and the mouse as programs that draw their own windows want
// them: every press, release and movement, as an event. /dev/input/event0
// is the keyboard and event1 the mouse, in the form Linux's have ("evdev"),
// so that programs which know those know these.
//
// The terminal (src/tty.rs) gets its characters from src/task/keyboard.rs
// all the same, unless somebody has asked for the keyboard alone.
// ============================================================

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

use crate::error::Error;
use crate::file::EventCounts;
use crate::scheduler;

/// What an event is about, and what it says.
pub type Change = (u16, u16, i32);

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const EV_MSC: u16 = 4;
const EV_REP: u16 = 0x14;

/// The end of what happened at one time.
const SYN_REPORT: u16 = 0;
/// Some events are missing before the next SYN_REPORT: nobody read them in
/// time.
const SYN_DROPPED: u16 = 3;
pub const MSC_SCAN: u16 = 4;

pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
/// The wheels again, in 120ths of a step.
pub const REL_WHEEL_HI_RES: u16 = 11;
pub const REL_HWHEEL_HI_RES: u16 = 12;

/// A place, from 0 to `hid::FARTHEST` each way.
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;
/// In the order that mice have them.
pub const BUTTONS: [u16; 5] = [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA];

/// How many bytes an event is: when (two u64s), then a `Change`.
const EVENT: usize = 24;
/// How many events wait for a reader before they're given up.
const MOST_WAITING: usize = 512;
/// A bit for each key and button there can be, in bytes.
const KEY_BYTES: usize = 0x300 / 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Device {
    Keyboard,
    Mouse,
    Tablet,
}

struct State {
    /// The keys or buttons that are down.
    down: [u8; KEY_BYTES],
    readers: Vec<Weak<Reader>>,
    /// The one that gets everything, if one asked for that.
    alone: Weak<Reader>,
    /// Where it last pointed.
    place: [i32; 2],
}

static KEYBOARD: Mutex<State> = Mutex::new(State::new());
static MOUSE: Mutex<State> = Mutex::new(State::new());
static TABLET: Mutex<State> = Mutex::new(State::new());

impl State {
    const fn new() -> State {
        State { down: [0; KEY_BYTES], readers: Vec::new(), alone: Weak::new(), place: [0; 2] }
    }
}

impl Device {
    /// The one with this device number, if it's one of them.
    pub fn numbered(number: u64) -> Option<Device> {
        [Device::Keyboard, Device::Mouse, Device::Tablet].into_iter().find(|device| device.number() == number)
    }

    pub fn number(self) -> u64 {
        crate::file::makedev(13, 64 + self as u64)
    }

    fn state(self) -> &'static Mutex<State> {
        match self {
            Device::Keyboard => &KEYBOARD,
            Device::Mouse => &MOUSE,
            Device::Tablet => &TABLET,
        }
    }

    fn name(self) -> &'static [u8] {
        match self {
            Device::Keyboard => b"Keyboard\0",
            Device::Mouse => b"Mouse\0",
            Device::Tablet => b"Tablet or touch screen\0",
        }
    }

    /// Bits for the kinds of event it can have, or which of kind `kind`.
    fn abilities(self, kind: u16, bits: &mut [u8]) {
        let mut set = |bit: u16| bits[bit as usize / 8] |= 1 << (bit % 8);
        match (self, kind) {
            (Device::Keyboard, EV_SYN) => [EV_SYN, EV_KEY, EV_MSC, EV_REP].into_iter().for_each(set),
            (Device::Mouse, EV_SYN) => [EV_SYN, EV_KEY, EV_REL].into_iter().for_each(set),
            (Device::Tablet, EV_SYN) => [EV_SYN, EV_KEY, EV_REL, EV_ABS].into_iter().for_each(set),
            (Device::Keyboard, EV_KEY) => {
                (1..=0x58).filter(|&code| !matches!(code, 84 | 85)).for_each(&mut set);
                EXTENDED.iter().for_each(|&(_, key)| set(key));
                set(KEY_PAUSE);
            }
            (Device::Mouse | Device::Tablet, EV_KEY) => BUTTONS.into_iter().for_each(set),
            (Device::Mouse, EV_REL) => [REL_X, REL_Y, REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES].into_iter().for_each(set),
            (Device::Tablet, EV_REL) => [REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES].into_iter().for_each(set),
            (Device::Tablet, EV_ABS) => [ABS_X, ABS_Y].into_iter().for_each(set),
            (Device::Keyboard, EV_MSC) => set(MSC_SCAN),
            _ => {}
        }
    }

    /// `changes` happened to it, at one time.
    pub fn report(self, changes: &[Change]) {
        if changes.is_empty() {
            return;
        }
        let uptime = crate::time::uptime_nanos();
        let (seconds, nanos) = crate::time::now();
        without_interrupts(|| {
            let mut state = self.state().lock();
            for &(_, code, value) in changes.iter().filter(|(kind, ..)| *kind == EV_ABS) {
                if let Some(place) = state.place.get_mut(code as usize) {
                    *place = value;
                }
            }
            for &(_, code, value) in changes.iter().filter(|(kind, ..)| *kind == EV_KEY) {
                let (byte, bit) = (&mut state.down[code as usize / 8], 1 << (code % 8));
                *byte = if value != 0 { *byte | bit } else { *byte & !bit };
            }
            let alone = state.alone.upgrade();
            state.readers.retain(|reader| {
                let Some(reader) = reader.upgrade() else { return false };
                if alone.as_ref().is_none_or(|alone| Arc::ptr_eq(alone, &reader)) {
                    reader.add(changes, (seconds, nanos / 1000), uptime);
                }
                true
            });
        });
    }

    fn is_down(self, key: u16) -> bool {
        without_interrupts(|| self.state().lock().down[key as usize / 8] & 1 << (key % 8) != 0)
    }
}

/// Whether a program has the keyboard to itself, so that the terminal isn't
/// to get what's typed.
pub fn keyboard_taken() -> bool {
    without_interrupts(|| KEYBOARD.lock().alone.strong_count() > 0)
}

// ------------------------------------------------------------------
// Programs that read them.
// ------------------------------------------------------------------

/// One of the devices, opened.
pub struct Reader {
    device: Device,
    /// Which clock its events' times are by, as Linux numbers them.
    clock: AtomicU64,
    waiting: Mutex<Waiting>,
}

#[derive(Default)]
struct Waiting {
    events: VecDeque<[u8; EVENT]>,
    counts: EventCounts,
}

const CLOCK_REALTIME: u64 = 0;
const CLOCK_MONOTONIC: u64 = 1;
const CLOCK_BOOTTIME: u64 = 7;

fn event((seconds, micros): (u64, u64), (kind, code, value): Change) -> [u8; EVENT] {
    let mut bytes = [0; EVENT];
    bytes[0..8].copy_from_slice(&seconds.to_le_bytes());
    bytes[8..16].copy_from_slice(&micros.to_le_bytes());
    bytes[16..18].copy_from_slice(&kind.to_le_bytes());
    bytes[18..20].copy_from_slice(&code.to_le_bytes());
    bytes[20..24].copy_from_slice(&value.to_le_bytes());
    bytes
}

impl Reader {
    pub fn new(device: Device) -> Arc<Reader> {
        let reader = Arc::new(Reader { device, clock: AtomicU64::new(CLOCK_REALTIME), waiting: Mutex::default() });
        without_interrupts(|| device.state().lock().readers.push(Arc::downgrade(&reader)));
        reader
    }

    pub fn device(&self) -> Device {
        self.device
    }

    pub fn channel(&self) -> scheduler::Channel {
        self as *const Reader as scheduler::Channel
    }

    /// With interrupts off.
    fn add(&self, changes: &[Change], real: (u64, u64), uptime: u64) {
        let time = match self.clock.load(Ordering::Relaxed) {
            CLOCK_REALTIME => real,
            _ => (uptime / 1_000_000_000, uptime % 1_000_000_000 / 1000),
        };
        {
            let mut waiting = self.waiting.lock();
            if waiting.events.len() + changes.len() + 1 > MOST_WAITING {
                // As on Linux: what's missing is said, and the reader asks
                // which keys are down.
                waiting.events.clear();
                waiting.events.push_back(event(time, (EV_SYN, SYN_DROPPED, 0)));
            }
            waiting.events.extend(changes.iter().map(|&change| event(time, change)));
            waiting.events.push_back(event(time, (EV_SYN, SYN_REPORT, 0)));
            waiting.counts.input += 1;
        }
        scheduler::wake(self.channel());
    }

    /// Take as many events as fit into `buf`; `None` if there are none.
    pub fn read(&self, buf: &mut [u8]) -> Result<Option<usize>, Error> {
        if buf.is_empty() {
            return Ok(Some(0));
        }
        if buf.len() < EVENT {
            return Err(Error::InvalidArgument);
        }
        without_interrupts(|| {
            let mut waiting = self.waiting.lock();
            let count = waiting.events.len().min(buf.len() / EVENT);
            for (event, out) in waiting.events.drain(..count).zip(buf.chunks_exact_mut(EVENT)) {
                out.copy_from_slice(&event);
            }
            Ok((count > 0).then_some(count * EVENT))
        })
    }

    /// Whether there's something to read, and the counts for epoll.
    pub fn status(&self) -> (bool, EventCounts) {
        without_interrupts(|| {
            let waiting = self.waiting.lock();
            (!waiting.events.is_empty(), waiting.counts)
        })
    }

    /// Have the device to oneself (EVIOCGRAB), or no longer.
    pub fn take(self: &Arc<Self>, alone: bool) -> Result<(), Error> {
        without_interrupts(|| {
            let mut state = self.device.state().lock();
            let mine = state.alone.upgrade().map(|holder| Arc::ptr_eq(&holder, self));
            match (alone, mine) {
                (true, Some(_)) => return Err(Error::Busy),
                (true, None) => state.alone = Arc::downgrade(self),
                (false, Some(true)) => state.alone = Weak::new(),
                (false, _) => return Err(Error::InvalidArgument),
            }
            Ok(())
        })
    }

    /// Have the times by another clock. What's waiting has the old one's, and
    /// goes.
    pub fn set_clock(&self, clock: u64) -> Result<(), Error> {
        if ![CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME].contains(&clock) {
            return Err(Error::InvalidArgument);
        }
        if self.clock.swap(clock, Ordering::Relaxed) != clock {
            without_interrupts(|| self.waiting.lock().events.clear());
        }
        Ok(())
    }

    /// Answer question `number` about the device, as Linux numbers them, in
    /// `answer`, which is zeros. How many bytes there are of it.
    pub fn ask(&self, number: u8, answer: &mut [u8; 256]) -> Result<usize, Error> {
        /// How many bytes of bits there are for each kind of event.
        fn bits(kind: u16) -> Option<usize> {
            Some(match kind {
                EV_KEY => KEY_BYTES,
                EV_SYN | EV_REL | EV_ABS | EV_MSC | 5 | 0x11 | 0x12 => 8,
                0x15 => 16,
                _ => return None,
            })
        }
        let mut put = |bytes: &[u8]| {
            answer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        };
        match number {
            0x01 => put(&0x01_0001u32.to_le_bytes()), // the version of all this
            0x02 if self.device == Device::Tablet => put(&[0x03, 0, 0, 0, 0, 0, 0, 0]), // by USB
            // On the keyboard controller (0x11): maker, product, version.
            0x02 if self.device == Device::Keyboard => put(&[0x11, 0, 1, 0, 1, 0, 0x41, 0xAB]),
            0x02 => put(&[0x11, 0, 2, 0, 1, 0, 0, 0]),
            // How keys repeat: after 500 ms, every 92 ms, as a keyboard does
            // by itself.
            0x03 if self.device == Device::Keyboard => put(&[0xF4, 1, 0, 0, 92, 0, 0, 0]),
            0x03 => Err(Error::NoSuchCall),
            0x06 => put(self.device.name()),
            0x07 if self.device == Device::Keyboard => put(b"isa0060/serio0/input0\0"),
            0x07 if self.device == Device::Mouse => put(b"isa0060/serio1/input0\0"),
            0x07 => Err(Error::NotFound),
            0x08 => Err(Error::NotFound), // no serial number
            0x09 => Ok(8),                // nothing special about it
            0x18 => without_interrupts(|| put(&self.device.state().lock().down)),
            0x19..=0x1B => Ok(8), // lights, sounds and switches that are on
            0x20..=0x3F => {
                let kind = number as u16 - 0x20;
                let size = bits(kind).ok_or(Error::InvalidArgument)?;
                self.device.abilities(kind, answer);
                Ok(size)
            }
            // Where it is, the least and the most, and how coarse it is
            // (three numbers, all 0).
            0x40 | 0x41 if self.device == Device::Tablet => {
                let place = without_interrupts(|| self.device.state().lock().place[number as usize & 1]);
                answer[0..4].copy_from_slice(&place.to_le_bytes());
                answer[8..12].copy_from_slice(&crate::hid::FARTHEST.to_le_bytes());
                Ok(24)
            }
            _ => Err(Error::InvalidArgument),
        }
    }
}

// ------------------------------------------------------------------
// The keyboard's codes.
// ------------------------------------------------------------------

const KEY_PAUSE: u16 = 119;
/// Keys whose codes come after an 0xE0, and Linux's numbers for them. The
/// rest have their code for a number.
const EXTENDED: &[(u8, u16)] = &[
    (0x10, 165), // back a track
    (0x19, 163), // and on
    (0x1C, 96),  // Enter among the numbers
    (0x1D, 97),  // Ctrl on the right
    (0x20, 113), // no sound
    (0x21, 140), // calculator
    (0x22, 164), // play or pause
    (0x24, 166), // stop
    (0x2E, 114), // quieter
    (0x30, 115), // louder
    (0x32, 172), // home page
    (0x35, 98),  // / among the numbers
    (0x37, 99),  // Print Screen
    (0x38, 100), // Alt on the right
    (0x46, KEY_PAUSE), // Pause with Ctrl
    (0x47, 102), // Home
    (0x48, 103), // up
    (0x49, 104), // Page Up
    (0x4B, 105), // left
    (0x4D, 106), // right
    (0x4F, 107), // End
    (0x50, 108), // down
    (0x51, 109), // Page Down
    (0x52, 110), // Insert
    (0x53, 111), // Delete
    (0x5B, 125), // the logo's keys
    (0x5C, 126),
    (0x5D, 127), // menu
    (0x5E, 116), // power
    (0x5F, 142), // sleep
    (0x63, 143), // wake up
];

/// Turns the keyboard's bytes into keys.
#[derive(Default)]
pub struct Keys {
    extended: bool,
    /// How many bytes of Pause are still to come: it sends six, for nothing
    /// but itself.
    pause: u8,
}

impl Keys {
    /// The next byte. The key, and whether it went down, if that was its last.
    pub fn next(&mut self, byte: u8) -> Option<(u16, bool)> {
        if self.pause > 0 {
            self.pause -= 1;
            // Its release never comes, so it's down for no time.
            return (self.pause == 0).then_some((KEY_PAUSE, true));
        }
        match byte {
            0xE0 => {
                self.extended = true;
                return None;
            }
            0xE1 => {
                (self.pause, self.extended) = (5, false);
                return None;
            }
            _ => {}
        }
        let (code, down) = (byte & 0x7F, byte & 0x80 == 0);
        let key = if core::mem::take(&mut self.extended) {
            // (0x2A and 0x36 are Shifts that nobody pressed.)
            EXTENDED.iter().find(|(from, _)| *from == code)?.1
        } else {
            (1..=0x58).contains(&code).then_some(code as u16)?
        };
        Some((key, down))
    }

    /// The next byte, for those who read the keyboard's events.
    pub fn report(&mut self, byte: u8) {
        let Some((key, down)) = self.next(byte) else { return };
        let keyboard = Device::Keyboard;
        let was = keyboard.is_down(key);
        let scan = (EV_MSC, MSC_SCAN, (byte & 0x7F) as i32);
        match (down, was) {
            // A key that's held says so again and again.
            (true, true) => keyboard.report(&[scan, (EV_KEY, key, 2)]),
            (true, false) => keyboard.report(&[scan, (EV_KEY, key, 1)]),
            (false, true) => keyboard.report(&[scan, (EV_KEY, key, 0)]),
            (false, false) => {}
        }
        if key == KEY_PAUSE && down {
            keyboard.report(&[(EV_KEY, key, 0)]);
        }
    }
}

#[test_case]
fn keys_from_bytes() {
    let mut keys = Keys::default();
    let mut all = |bytes: &[u8], expected: &[(u16, bool)]| {
        let mut expected = expected.iter().copied();
        bytes.iter().filter_map(|&byte| keys.next(byte)).for_each(|key| assert_eq!(Some(key), expected.next()));
        assert_eq!(expected.next(), None);
    };
    all(&[0x1E, 0x9E], &[(30, true), (30, false)]); // a
    all(&[0xE0, 0x48, 0xE0, 0xC8, 0x48], &[(103, true), (103, false), (72, true)]); // up, and 8
    all(&[0xE0, 0x2A, 0xE0, 0x37], &[(99, true)]); // Print Screen
    all(&[0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5, 0x01], &[(119, true), (1, true)]); // Pause, Esc
    all(&[0x00, 0x7F, 0xE0, 0x01], &[]);
}
