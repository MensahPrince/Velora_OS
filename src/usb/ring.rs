// ============================================================
// usb/ring.rs
// The lists in memory by which Velora and a USB controller talk (the xHCI
// specification, 4.9 and 6.4). An entry is four words. The lowest bit of
// the last one, the "cycle" bit, says whose it is: each time round the
// ring it means the opposite, so nothing has to be cleared, and neither
// side has to ask how far the other is.
//
//   Ring     what Velora asks for: commands, and transfers. Its last entry
//            only leads back to the first.
//   Events   what the controller has to say.
//
// Nothing here touches a controller, so tests/usb.rs can play its part.
// ============================================================

use core::sync::atomic::{fence, Ordering};

/// One entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C, align(16))]
pub struct Entry(pub [u32; 4]);

pub const CYCLE: u32 = 1 << 0;
/// In a link: the cycle bit changes its meaning from here on.
pub const TOGGLE: u32 = 1 << 1;
/// The next entry belongs to the same transfer.
pub const CHAIN: u32 = 1 << 4;
const LINK: u32 = 6;

impl Entry {
    /// One of this kind, about `address`.
    pub fn new(kind: u32, address: u64, length: u32, flags: u32) -> Entry {
        Entry([address as u32, (address >> 32) as u32, length, kind << 10 | flags & !CYCLE])
    }
    pub fn kind(&self) -> u32 {
        self.0[3] >> 10 & 0x3F
    }
    pub fn address(&self) -> u64 {
        self.0[0] as u64 | (self.0[1] as u64) << 32
    }
    /// In an event: how it ended.
    pub fn code(&self) -> u32 {
        self.0[2] >> 24
    }
}

/// Entries that Velora fills and the controller empties.
pub struct Ring {
    at: *mut Entry,
    /// Where the controller finds them.
    address: u64,
    length: usize,
    next: usize,
    cycle: u32,
}

unsafe impl Send for Ring {}

impl Ring {
    /// # Safety
    /// `at` has to be `length` entries of zeros, at `address` for the
    /// controller, that are used for nothing else as long as this is.
    pub unsafe fn new(at: *mut Entry, address: u64, length: usize) -> Ring {
        assert!(length >= 4);
        Ring { at, address, length, next: 0, cycle: CYCLE }
    }

    /// Where the controller is to begin, with the cycle bit it's to expect.
    pub fn start(&self) -> u64 {
        self.address + (self.next * size_of::<Entry>()) as u64 | self.cycle as u64
    }

    fn write(&mut self, index: usize, words: [u32; 4]) {
        let words_at = unsafe { self.at.add(index) } as *mut u32;
        for (i, word) in words.into_iter().enumerate() {
            unsafe { words_at.add(i).write_volatile(word) };
        }
    }

    /// Add what belongs together, and give the address of its last entry,
    /// by which the controller will say that it's done. None if it doesn't
    /// fit. What was added before has to be done by now.
    pub fn add(&mut self, entries: &[Entry]) -> Option<u64> {
        if entries.is_empty() || entries.len() > self.length - 2 {
            return None;
        }
        let (first, first_cycle) = (self.next, self.cycle);
        let mut last = first;
        for (i, entry) in entries.iter().enumerate() {
            let [a, b, c, d] = entry.0;
            // The first isn't the controller's until all are there.
            let cycle = if i == 0 { self.cycle ^ CYCLE } else { self.cycle };
            self.write(self.next, [a, b, c, d & !CYCLE | cycle]);
            last = self.next;
            self.next += 1;
            if self.next == self.length - 1 {
                // What belongs together may go on past the link.
                let link = Entry::new(LINK, self.address, 0, TOGGLE | d & CHAIN);
                let [a, b, c, d] = link.0;
                self.write(self.next, [a, b, c, d | self.cycle]);
                self.next = 0;
                self.cycle ^= CYCLE;
            }
        }
        fence(Ordering::SeqCst);
        let control = entries[0].0[3] & !CYCLE | first_cycle;
        unsafe { (self.at.add(first) as *mut u32).add(3).write_volatile(control) };
        fence(Ordering::SeqCst);
        Some(self.address + (last * size_of::<Entry>()) as u64)
    }
}

/// Entries that the controller fills and Velora empties.
pub struct Events {
    at: *const Entry,
    address: u64,
    length: usize,
    next: usize,
    cycle: u32,
}

unsafe impl Send for Events {}

impl Events {
    /// # Safety
    /// As for `Ring::new`.
    pub unsafe fn new(at: *const Entry, address: u64, length: usize) -> Events {
        Events { at, address, length, next: 0, cycle: CYCLE }
    }

    /// The next one, if there is one.
    pub fn take(&mut self) -> Option<Entry> {
        let words = unsafe { self.at.add(self.next) } as *const u32;
        let control = unsafe { words.add(3).read_volatile() };
        if control & CYCLE != self.cycle {
            return None;
        }
        // The rest counts only once that bit says so.
        fence(Ordering::SeqCst);
        let word = |i| unsafe { words.add(i).read_volatile() };
        let entry = Entry([word(0), word(1), word(2), control]);
        self.next += 1;
        if self.next == self.length {
            self.next = 0;
            self.cycle ^= CYCLE;
        }
        Some(entry)
    }

    /// Up to where they've been taken.
    pub fn taken(&self) -> u64 {
        self.address + (self.next * size_of::<Entry>()) as u64
    }
}
