// ============================================================
// i2c/pins.rs
// The pin by which a touchpad tells that it has something to say. Velora
// looks at it, rather than being interrupted by it. Which register a pin's
// number means differs between Intel's chips; for those that aren't here, the
// touchpad itself is asked every time.
// ============================================================

use crate::memory;

/// Pins with numbers in a row: the first number the firmware uses for them,
/// how many there are, in which block of registers, and which is the first
/// one there.
struct Group {
    first: u16,
    count: u16,
    block: usize,
    at: u16,
}

/// 11th, 12th and 13th generation laptops (Tiger Lake-LP, Alder Lake-P).
const NEWER_LAPTOPS: [Group; 11] = [
    Group { first: 0, count: 26, block: 0, at: 0 },
    Group { first: 32, count: 16, block: 0, at: 26 },
    Group { first: 64, count: 25, block: 0, at: 42 },
    Group { first: 96, count: 8, block: 1, at: 0 },
    Group { first: 128, count: 24, block: 1, at: 8 },
    Group { first: 160, count: 21, block: 1, at: 32 },
    Group { first: 192, count: 24, block: 1, at: 53 },
    Group { first: 256, count: 24, block: 2, at: 0 },
    Group { first: 288, count: 25, block: 2, at: 24 },
    Group { first: 320, count: 25, block: 2, at: 55 },
    Group { first: 352, count: 8, block: 3, at: 0 },
];

/// Where a block says its pins' registers begin, and how far apart they are.
const PINS_AT: u64 = 0x0C;
const APART: u64 = 16;
/// In a pin's register: whether it's up; whether that can't be told; and
/// what it's used for, if it isn't a plain pin.
const UP: u32 = 1 << 1;
const DEAF: u32 = 1 << 9;
const OTHER_USE: u32 = 0xF << 10;

#[derive(Clone)]
pub struct Pin {
    register: u64,
    low: bool,
}

impl Pin {
    /// `kind` is what has the pins, and `blocks` is where its registers are.
    /// `low`: down means yes.
    pub fn new(kind: &str, blocks: &[u64], number: u16, low: bool) -> Option<Pin> {
        let groups = match kind {
            "INT34C5" | "INTC1055" => &NEWER_LAPTOPS,
            _ => return None,
        };
        let group = groups.iter().find(|group| (group.first..group.first + group.count).contains(&number))?;
        let block = memory::map_registers(*blocks.get(group.block)?, 0x1000)?;
        let begin = unsafe { ((block + PINS_AT) as *const u32).read_volatile() };
        if begin == 0 || begin > 0xF000 {
            return None;
        }
        let at = begin as u64 + (group.at + number - group.first) as u64 * APART;
        let pin = Pin { register: memory::map_registers(blocks[group.block] + at, 4)?, low };
        pin.asks().map(|_| pin)
    }

    /// Whether the device has something to say. None if the pin can't tell.
    pub fn asks(&self) -> Option<bool> {
        let state = unsafe { (self.register as *const u32).read_volatile() };
        (state != !0 && state & (DEAF | OTHER_USE) == 0).then_some((state & UP == 0) == self.low)
    }
}
