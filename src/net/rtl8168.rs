// ============================================================
// net/rtl8168.rs
// Realtek's gigabit wired chips, the RTL8168 and RTL8111, found in a great
// many PCs; and the RTL8139C+ before them, which QEMU imitates. Those two
// share their main registers and the layout of their rings, so what sends
// and receives here can be tried in a virtual machine.
//
// "8168" on the PCI bus stands for some fifteen years of chips. Which one
// it is, is in a register of the chip's own (`Version`), and each kind
// wants its own settings when it starts. This knows the G and H kinds.
// Most of those settings have no public explanation: the values are from
// reading Linux's driver (r8169), as reference only.
//
// Sending and receiving each have a ring of 16-byte descriptors in memory.
// The top bit of a descriptor says whose it is: the chip's, to fill or
// send, or Velora's again. There's no head or tail register: the chip goes
// round by itself, and is told to look when there's something to send.
//
// Not done: the small program for the PHY that Realtek has for some of
// these (Linux goes on without it too), and saving power.
// ============================================================

use super::card::Link;
use crate::interrupts::{MESSAGE_LINE, MESSAGE_VECTOR};
use crate::memory;
use crate::pci;
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicU64, AtomicU8, Ordering};

const VENDOR_REALTEK: u16 = 0x10EC;
const DEVICE_8139: u16 = 0x8139;
/// (The 8161 is the same thing under another number.)
const DEVICES_8168: [u16; 2] = [0x8168, 0x8161];

// Registers both have.
const MAC: u64 = 0x00;
const MULTICAST: u64 = 0x08;
const COUNTERS: u64 = 0x10;
const TX_RING: u64 = 0x20;
const TX_RING_URGENT: u64 = 0x28;
const COMMAND: u64 = 0x37;
const INTERRUPT_MASK: u64 = 0x3C;
const INTERRUPT_STATUS: u64 = 0x3E;
const TX_CONFIG: u64 = 0x40;
const RX_CONFIG: u64 = 0x44;
const LOCK: u64 = 0x50;
const CPLUS_COMMAND: u64 = 0xE0;
const RX_RING: u64 = 0xE4;

// The 8139's own.
const MEDIA_STATUS_8139: u64 = 0x58;
/// What this end offers, and what the other does.
const MII_OFFERS_8139: [u64; 2] = [0x66, 0x68];
const TX_POLL_8139: u64 = 0xD9;

// The 8168's own.
const EEE_LED: u64 = 0x1B;
const TX_POLL: u64 = 0x38;
const CONFIG2: u64 = 0x53;
const CONFIG3: u64 = 0x54;
const CONFIG5: u64 = 0x56;
const PHY_STATUS: u64 = 0x6C;
const ERI_DATA: u64 = 0x70;
const ERI_ADDRESS: u64 = 0x74;
const EPHY: u64 = 0x80;
const MAC_OCP: u64 = 0xB0;
const PHY_OCP: u64 = 0xB8;
const POWER: u64 = 0xD0;
const MCU: u64 = 0xD3;
const RX_MAX_SIZE: u64 = 0xDA;
const INTERRUPT_DELAY: u64 = 0xE2;
const TX_MAX_SIZE: u64 = 0xEC;
const MISC: u64 = 0xF0;
const MISC_1: u64 = 0xF2;

/// COUNTERS: write them to memory. Clear when that's done.
const COUNTERS_DUMP: u32 = 1 << 3;
const COMMAND_RESET: u8 = 1 << 4;
const COMMAND_RUN: u8 = 1 << 3 | 1 << 2;
const UNLOCKED: u8 = 0xC0;
/// Received, receive error, sent, send error, link changed.
const INTERRUPTS: u16 = 0b10_1111;
/// Frames to anyone, to this address, to groups and to all.
const RX_ACCEPT: u32 = 0x0F;
/// Move as much at once as the bus will take.
const RX_BURST: u32 = 7 << 8;
/// The same for sending, and the usual gap between frames.
const TX_CONFIG_VALUE: u32 = 7 << 8 | 3 << 24;
const POLL_NORMAL: u8 = 1 << 6;
/// MISC: nothing gets in from the cable.
const RX_GATE: u32 = 1 << 19;
/// MCU: the chip's firmware has it, for waking the PC over the network.
const MCU_OUT_OF_BAND: u8 = 1 << 7;
const MCU_EMPTY: u8 = 1 << 5 | 1 << 4;
const MCU_LISTS_READY: u8 = 1 << 1;
/// What the registers behind ERI, EPHY and OCP are written with, and say
/// when they've something to read.
const FLAG: u32 = 1 << 31;

// A descriptor's first word.
const OWNED_BY_CHIP: u32 = 1 << 31;
const RING_END: u32 = 1 << 30;
const WHOLE_FRAME: u32 = 1 << 29 | 1 << 28;

/// Ring sizes: at most 256 fit the page each ring has. (The 8139's have at
/// most 64.)
const RX_COUNT: usize = 64;
const TX_COUNT: usize = 32;
const BUFFER_SIZE: u64 = 2048;
const FRAME_MIN: usize = 60;
/// The largest frame with a 1500-byte MTU.
const FRAME_MAX: usize = 1514;
const CHECKSUM: usize = 4;
/// What the start of a receive buffer is filled with, and how much of it.
const MARK: u8 = 0xA5;
const MARKED: usize = 64;

/// Ways to receive, tried in turn while what comes in is junk (see
/// `Realtek::judge`): on the first real chip most of it was, and it isn't
/// known why.
#[derive(Clone, Copy)]
struct Way {
    name: &'static str,
    /// The size of each buffer.
    size: u64,
    /// Whether the chip may say, with what it writes, that the processor's
    /// caches needn't be looked at, or that the order doesn't matter.
    hints: bool,
    /// Bits of RX_CONFIG.
    config: u32,
}

const WAYS: [Way; 4] = [
    Way { name: "as first written", size: BUFFER_SIZE, hints: true, config: 1 << 15 | 1 << 14 | 1 << 11 },
    Way { name: "no PCI Express hints", size: BUFFER_SIZE, hints: false, config: 1 << 15 | 1 << 14 | 1 << 11 },
    Way { name: "16 KiB buffers", size: BUFFER_LARGEST, hints: false, config: 1 << 15 | 1 << 14 | 1 << 11 },
    Way { name: "one descriptor at a time", size: BUFFER_LARGEST, hints: false, config: 1 << 11 },
];
const BUFFER_LARGEST: u64 = 16384;
/// Junk frames before the next way is tried.
const JUNK_MAX: u32 = 3;

static REGISTERS: AtomicU64 = AtomicU64::new(0);
static IRQ_LINE: AtomicU8 = AtomicU8::new(0xFF);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Version {
    /// RTL8139C+
    Plus,
    /// RTL8168G
    G,
    /// RTL8168GU
    Gu,
    /// RTL8168H
    H,
}

fn virt(phys: u64) -> *mut u8 {
    (memory::physical_memory_offset().as_u64() + phys) as *mut u8
}

fn pause_micros(microseconds: u64) {
    let until = crate::time::uptime_nanos() + microseconds * 1000;
    while crate::time::uptime_nanos() < until {
        core::hint::spin_loop();
    }
}

/// The registers, by where they start. They're of 1, 2 and 4 bytes, and
/// have to be used as what they are.
#[derive(Clone, Copy)]
struct Registers(u64);

impl Registers {
    fn read8(self, at: u64) -> u8 {
        unsafe { core::ptr::read_volatile((self.0 + at) as *const u8) }
    }
    fn read16(self, at: u64) -> u16 {
        unsafe { core::ptr::read_volatile((self.0 + at) as *const u16) }
    }
    fn read32(self, at: u64) -> u32 {
        unsafe { core::ptr::read_volatile((self.0 + at) as *const u32) }
    }
    fn write8(self, at: u64, value: u8) {
        unsafe { core::ptr::write_volatile((self.0 + at) as *mut u8, value) }
    }
    fn write16(self, at: u64, value: u16) {
        unsafe { core::ptr::write_volatile((self.0 + at) as *mut u16, value) }
    }
    fn write32(self, at: u64, value: u32) {
        unsafe { core::ptr::write_volatile((self.0 + at) as *mut u32, value) }
    }
    fn change8(self, at: u64, clear: u8, set: u8) {
        self.write8(at, self.read8(at) & !clear | set);
    }

    /// Wait until `done`, at most `microseconds`: whether it was.
    fn wait(self, microseconds: u64, done: impl Fn(Registers) -> bool) -> bool {
        // (By the clock: `done` may take a while itself.)
        let until = crate::time::uptime_nanos() + microseconds * 1000;
        while crate::time::uptime_nanos() < until {
            if done(self) {
                return true;
            }
            pause_micros(10);
        }
        done(self)
    }

    fn reset(self) -> bool {
        self.write8(COMMAND, COMMAND_RESET);
        self.wait(100_000, |r| r.read8(COMMAND) & COMMAND_RESET == 0)
    }

    // The 8168 has more registers than fit, in groups that are each reached
    // through one or two of these.

    /// "ERI": 32-bit registers; `bytes` has a bit for each byte to write.
    fn eri_write(self, at: u32, bytes: u32, value: u32) {
        self.write32(ERI_DATA, value);
        self.write32(ERI_ADDRESS, FLAG | bytes << 12 | at);
        self.wait(10_000, |r| r.read32(ERI_ADDRESS) & FLAG == 0);
    }
    fn eri_read(self, at: u32) -> Option<u32> {
        self.write32(ERI_ADDRESS, 0xF << 12 | at);
        self.wait(10_000, |r| r.read32(ERI_ADDRESS) & FLAG != 0).then(|| self.read32(ERI_DATA))
    }
    fn eri_change(self, at: u32, clear: u32, set: u32) {
        if let Some(value) = self.eri_read(at) {
            self.eri_write(at, 0xF, value & !clear | set);
        }
    }

    /// The part that talks to the PCI Express lanes.
    fn ephy_change(self, at: u32, clear: u16, set: u16) {
        self.write32(EPHY, at << 16);
        if self.wait(1000, |r| r.read32(EPHY) & FLAG != 0) {
            let value = self.read32(EPHY) as u16 & !clear | set;
            self.write32(EPHY, FLAG | at << 16 | value as u32);
            self.wait(1000, |r| r.read32(EPHY) & FLAG == 0);
            pause_micros(10);
        }
    }

    /// The MAC's inner registers.
    fn mac_write(self, at: u32, value: u16) {
        self.write32(MAC_OCP, FLAG | at << 15 | value as u32);
    }
    fn mac_read(self, at: u32) -> u16 {
        self.write32(MAC_OCP, at << 15);
        self.read32(MAC_OCP) as u16
    }
    fn mac_change(self, at: u32, clear: u16, set: u16) {
        self.mac_write(at, self.mac_read(at) & !clear | set);
    }

    /// The PHY's registers.
    fn phy_write(self, at: u32, value: u16) {
        self.write32(PHY_OCP, FLAG | at << 15 | value as u32);
        self.wait(1000, |r| r.read32(PHY_OCP) & FLAG == 0);
    }
    fn phy_read(self, at: u32) -> Option<u16> {
        self.write32(PHY_OCP, at << 15);
        self.wait(1000, |r| r.read32(PHY_OCP) & FLAG != 0).then(|| self.read32(PHY_OCP) as u16)
    }
    fn phy_change(self, at: u32, clear: u16, set: u16) {
        if let Some(value) = self.phy_read(at) {
            self.phy_write(at, value & !clear | set);
        }
    }
    /// And its parameters, behind two of those.
    fn phy_parameter(self, which: u16, clear: u16, set: u16) {
        self.phy_write(paged(0xA43, 0x13), which);
        self.phy_change(paged(0xA43, 0x14), clear, set);
    }
}

/// Where a register of the PHY's is: the standard ones, and those in pages.
const fn standard(number: u32) -> u32 {
    0xA400 + number * 2
}
const fn paged(page: u32, number: u32) -> u32 {
    (page << 4) + (number - 0x10) * 2
}

/// A descriptor.
#[repr(C)]
#[derive(Clone, Copy)]
struct Descriptor {
    /// Whose it is, what it has, and how long that is.
    state: u32,
    tag: u32,
    address: u64,
}

/// A ring, and its buffers.
struct Ring {
    phys: u64,
    buffers: Vec<u64>,
    next: usize,
}

impl Ring {
    fn new(count: usize) -> Option<Ring> {
        let phys = memory::allocate_contiguous(1)?.start_address().as_u64();
        unsafe { core::ptr::write_bytes(virt(phys), 0, 4096) };
        let mut buffers = Vec::new();
        // Two to a page.
        for _ in 0..count / 2 {
            let page = memory::allocate_contiguous(1)?.start_address().as_u64();
            buffers.extend([page, page + BUFFER_SIZE]);
        }
        Some(Ring { phys, buffers, next: 0 })
    }

    /// For receiving: `size` bytes for each of `count` from `area` on, all
    /// the chip's.
    fn lay_out(&mut self, area: u64, count: usize, size: u64) {
        self.buffers = (0..count as u64).map(|index| area + index * size).collect();
        self.next = 0;
        for index in 0..count {
            self.give_empty(index, size);
        }
    }

    /// Give a buffer to be received into, marked, to see whether the chip
    /// has written there.
    fn give_empty(&mut self, index: usize, size: u64) {
        unsafe { core::ptr::write_bytes(virt(self.buffers[index]), MARK, MARKED) };
        self.give(index, 0, (size as usize).min(0x3FFF));
    }

    fn at(&self, index: usize) -> *mut Descriptor {
        unsafe { (virt(self.phys) as *mut Descriptor).add(index) }
    }

    fn state(&self, index: usize) -> u32 {
        let state = unsafe { core::ptr::read_volatile(&raw const (*self.at(index)).state) };
        fence(Ordering::SeqCst);
        state
    }

    /// Give descriptor `index` to the chip, `length` bytes of its buffer.
    fn give(&mut self, index: usize, flags: u32, length: usize) {
        let end = if index + 1 == self.buffers.len() { RING_END } else { 0 };
        let descriptor = self.at(index);
        unsafe {
            core::ptr::write_volatile(&raw mut (*descriptor).address, self.buffers[index]);
            core::ptr::write_volatile(&raw mut (*descriptor).tag, 0);
            // What hands it over is last.
            fence(Ordering::SeqCst);
            core::ptr::write_volatile(&raw mut (*descriptor).state, OWNED_BY_CHIP | end | flags | length as u32);
        }
        fence(Ordering::SeqCst);
    }

    fn advance(&mut self) {
        self.next = (self.next + 1) % self.buffers.len();
    }
}

/// For finding out what's wrong on a PC from a photo of `dmesg`: some time
/// after the link comes up, what the chip has counted itself; and each new
/// kind of frame that comes in, up to `SEEN_MAX`.
struct Notes {
    /// Where the chip writes its counters.
    page: u64,
    /// When to log them next (uptime, in seconds), and how many times more.
    due: Option<(u64, u32)>,
    seen: Vec<([u8; 6], u16, u8, u16)>,
}

const SEEN_MAX: usize = 12;

impl Notes {
    fn frame(&mut self, frame: &[u8]) {
        if self.seen.len() >= SEEN_MAX {
            return;
        }
        let word = |at: usize| u16::from_be_bytes([frame[at], frame[at + 1]]);
        let mut from = [0u8; 6];
        from.copy_from_slice(&frame[6..12]);
        let kind = word(12);
        // IPv4: the protocol, and the port it's for.
        let (protocol, port) = match kind {
            0x0800 if frame.len() >= 38 && frame[14] == 0x45 => (frame[23], if matches!(frame[23], 6 | 17) { word(36) } else { 0 }),
            _ => (0, 0),
        };
        if self.seen.contains(&(from, kind, protocol, port)) {
            return;
        }
        self.seen.push((from, kind, protocol, port));
        let [a, b, c, ..] = from;
        crate::serial_println!(
            "[net]   in: {} bytes from {:02x}:{:02x}:{:02x}.. to {}, type {:04x} protocol {} port {}",
            frame.len(), a, b, c, if frame[0] & 1 != 0 { "all" } else { "me" }, kind, protocol, port
        );
    }
}

pub struct Realtek {
    registers: Registers,
    version: Version,
    rx: Ring,
    tx: Ring,
    /// Descriptors given to the chip to send, and not seen sent yet.
    tx_pending: usize,
    link: Link,
    notes: Notes,
    device: pci::Device,
    /// The receive buffers, and how they're used.
    area: u64,
    way: usize,
    good: u32,
    junk: u32,
    pub mac: [u8; 6],
    pub model: &'static str,
}

impl Realtek {
    /// Find a chip and start it.
    pub fn probe(devices: &[pci::Device]) -> Option<Realtek> {
        let device = devices.iter().find(|d| {
            // (Only the C+ kind of 8139, from revision 0x20 on, has rings.)
            d.vendor == VENDOR_REALTEK
                && (DEVICES_8168.contains(&d.device) || d.device == DEVICE_8139 && d.read32(8) as u8 >= 0x20)
        })?;
        device.power_on();
        // Its registers are in I/O ports too, and which comes first differs.
        let phys = (0..6).find_map(|index| device.memory_bar(index))?;
        let Some(base) = memory::device_memory(phys, 4096) else {
            crate::serial_println!("[net]   Realtek {:04x}: its registers at {:#x} can't be reached", device.device, phys);
            return None;
        };
        let registers = Registers(base);
        device.enable(pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER);

        let (version, model) = if device.device == DEVICE_8139 {
            (Version::Plus, "RTL8139C+")
        } else {
            let number = registers.read32(TX_CONFIG) >> 20 & 0x7CF;
            crate::serial_println!(
                "[net]   Realtek {:04x} revision {:02x}, version {:03x}",
                device.device, device.read32(8) as u8, number
            );
            match number {
                0x4C0 => (Version::G, "RTL8168G"),
                0x509 => (Version::Gu, "RTL8168GU"),
                0x541 | 0x6C0 => (Version::H, "RTL8168H"),
                _ => {
                    crate::serial_println!("[net]   ...which this doesn't know how to start");
                    return None;
                }
            }
        };

        // Quiet first: nothing accepted, no interrupts.
        registers.write32(RX_CONFIG, RX_BURST);
        registers.write16(INTERRUPT_MASK, 0);
        registers.write16(INTERRUPT_STATUS, !0);
        if version != Version::Plus {
            device.no_link_naps();
            take_over(registers);
        }
        if !registers.reset() {
            crate::serial_println!("[net]   {}: it doesn't come out of its reset", model);
            return None;
        }

        let mac = own_address(registers, version);
        let Some(mac) = mac else {
            crate::serial_println!("[net]   {}: no address of its own", model);
            return None;
        };
        let mut card = Realtek {
            registers,
            version,
            rx: Ring::new(0)?,
            tx: Ring::new(TX_COUNT)?,
            tx_pending: 0,
            link: Link::DOWN,
            notes: Notes { page: memory::allocate_contiguous(1)?.start_address().as_u64(), due: None, seen: Vec::new() },
            device: *device,
            area: memory::allocate_contiguous(RX_COUNT as u64 * BUFFER_LARGEST / 4096)?.start_address().as_u64(),
            way: 0,
            good: 0,
            junk: 0,
            mac,
            model,
        };
        card.rx.lay_out(card.area, RX_COUNT, WAYS[0].size);
        if version != Version::Plus {
            crate::serial_println!("[net]   its rings are at {:x} and {:x}, its buffers at {:x}", card.rx.phys, card.tx.phys, card.area);
            start_phy(registers, version);
        }
        card.start();

        let by_message = crate::apic::message_interrupts(device, MESSAGE_VECTOR);
        REGISTERS.store(base, Ordering::SeqCst);
        IRQ_LINE.store(if by_message { MESSAGE_LINE } else { device.irq_line }, Ordering::SeqCst);
        registers.write16(INTERRUPT_MASK, INTERRUPTS);
        Some(card)
    }

    /// Set the chip up, after its reset, and turn it on.
    fn start(&self) {
        let r = self.registers;
        r.write8(LOCK, UNLOCKED);
        let [a, b, c, d, e, f] = self.mac;
        r.write32(MAC + 4, u32::from_le_bytes([e, f, 0, 0]));
        r.write32(MAC, u32::from_le_bytes([a, b, c, d]));
        if self.version == Version::Plus {
            // The rings, both ways. They have to be on before they're told
            // where they are.
            r.write16(CPLUS_COMMAND, 0b11);
        } else {
            // No help with checksums or VLANs.
            r.write16(CPLUS_COMMAND, r.read16(CPLUS_COMMAND) & 0x2003);
            settings(r, self.version);
            r.write16(INTERRUPT_DELAY, 0);
            r.write16(RX_MAX_SIZE, WAYS[self.way].size as u16);
        }
        for (register, phys) in [(TX_RING_URGENT, 0), (TX_RING, self.tx.phys), (RX_RING, self.rx.phys)] {
            r.write32(register + 4, (phys >> 32) as u32);
            r.write32(register, phys as u32);
        }
        r.write8(LOCK, 0);
        r.read8(COMMAND); // (makes the writes arrive)

        r.write8(COMMAND, COMMAND_RUN);
        let (rx, tx) = match self.version {
            Version::Plus => (7 << 13, 0),
            _ => (WAYS[self.way].config, 1 << 7),
        };
        r.write32(TX_CONFIG, TX_CONFIG_VALUE | tx);
        r.write32(MULTICAST + 4, !0);
        r.write32(MULTICAST, !0);
        r.write32(RX_CONFIG, rx | RX_BURST | RX_ACCEPT);
    }

    pub fn irq_line(&self) -> u8 {
        IRQ_LINE.load(Ordering::SeqCst)
    }

    fn read_link(&self) -> Link {
        if self.version == Version::Plus {
            let status = self.registers.read8(MEDIA_STATUS_8139);
            let both = MII_OFFERS_8139.map(|offer| self.registers.read16(offer)).into_iter().fold(!0, |a, b| a & b);
            let full = both & (1 << 8 | 1 << 6) != 0;
            return Link { up: status & 1 << 2 == 0, speed: if status & 1 << 3 != 0 { 10 } else { 100 }, full };
        }
        let status = self.registers.read8(PHY_STATUS);
        let speed = if status & 1 << 4 != 0 { 1000 } else if status & 1 << 3 != 0 { 100 } else { 10 };
        // (Gigabit is always both ways at once.)
        Link { up: status & 1 << 1 != 0, speed, full: speed == 1000 || status & 1 != 0 }
    }

    pub fn link_up(&self) -> bool {
        self.read_link().up
    }

    /// Have the chip look for something to send.
    fn ring_bell(&self) {
        let register = if self.version == Version::Plus { TX_POLL_8139 } else { TX_POLL };
        self.registers.write8(register, POLL_NORMAL);
    }

    /// Send one Ethernet frame. False if every send buffer is still the
    /// chip's, or the frame is too big.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.reclaim();
        if frame.len() > FRAME_MAX || self.tx_pending >= TX_COUNT - 1 {
            return false;
        }
        let index = self.tx.next;
        let length = frame.len().max(FRAME_MIN);
        let buffer = virt(self.tx.buffers[index]);
        unsafe {
            core::ptr::copy_nonoverlapping(frame.as_ptr(), buffer, frame.len());
            core::ptr::write_bytes(buffer.add(frame.len()), 0, length - frame.len());
        }
        self.tx.give(index, WHOLE_FRAME, length);
        self.tx.advance();
        self.tx_pending += 1;
        self.ring_bell();
        true
    }

    /// Count a frame as good or junk, and show the junk. In all the junk seen
    /// so far, the type was also in the sender's
    /// address, four bytes before, as if four bytes were there again and
    /// again.
    fn judge(&mut self, index: usize, state: u32, data: &[u8]) {
        let unwritten = data[..14].iter().all(|byte| *byte == MARK);
        if !unwritten && data[8..10] != data[12..14] {
            self.good += 1;
            // (Often enough to see that it goes on.)
            if matches!(self.good, 1 | 10 | 50) {
                crate::serial_println!("[net]   way {} ({}): {} good, {} junk", self.way, WAYS[self.way].name, self.good, self.junk);
            }
            return;
        }
        self.junk += 1;
        if self.junk <= 2 {
            let hex = |bytes: &[u8]| bytes.iter().map(|byte| alloc::format!("{:02x}", byte)).collect::<alloc::string::String>();
            let after = unsafe { core::slice::from_raw_parts(virt(self.rx.buffers[index]), 24) };
            crate::serial_println!(
                "[net]   junk{}: slot {} state {:x} length {}: {} .. {}, now {}",
                if unwritten { " (not written)" } else { "" }, index, state, data.len(),
                hex(&data[..data.len().min(24)]), hex(&data[data.len() - 8..]), hex(after)
            );
        }
    }

    /// Start the chip again to receive in the next way.
    fn next_way(&mut self) {
        crate::serial_println!("[net]   way {} ({}): {} good, {} junk", self.way, WAYS[self.way].name, self.good, self.junk);
        self.way += 1;
        (self.good, self.junk) = (0, 0);
        let way = WAYS[self.way];
        crate::serial_println!("[net]   trying way {} ({})", self.way, way.name);
        let r = self.registers;
        r.write16(INTERRUPT_MASK, 0);
        r.write32(RX_CONFIG, RX_BURST);
        take_over(r);
        if !r.reset() {
            crate::serial_println!("[net]   it doesn't come out of its reset");
        }
        if !way.hints {
            self.device.no_hints();
        }
        // What was waiting to be sent is lost, as packets may be.
        unsafe { core::ptr::write_bytes(virt(self.tx.phys), 0, 4096) };
        self.tx.next = 0;
        self.tx_pending = 0;
        self.rx.lay_out(self.area, RX_COUNT, way.size);
        self.start();
    }

    /// What the chip has counted since it was started, if it's time.
    fn log_counters(&mut self) {
        let now = crate::time::uptime_nanos() / 1_000_000_000;
        let Some((_, left)) = self.notes.due.filter(|due| now >= due.0) else { return };
        self.notes.due = (left > 0).then(|| (now + 30, left - 1));
        let (r, page) = (self.registers, self.notes.page);
        r.write32(COUNTERS + 4, (page >> 32) as u32);
        r.write32(COUNTERS, page as u32);
        r.write32(COUNTERS, page as u32 | COUNTERS_DUMP);
        if !r.wait(10_000, |r| r.read32(COUNTERS) & COUNTERS_DUMP == 0) {
            crate::serial_println!("[net]   the chip doesn't give its counters");
            return;
        }
        fence(Ordering::SeqCst);
        let word = |at: u64| unsafe { core::ptr::read_volatile(virt(page + at) as *const u32) };
        crate::serial_println!(
            "[net]   the chip counts: sent {} (errors {}, waiting {}), received {} (to me {}, to all {}, errors {}, missed {})",
            word(0), word(16), self.tx_pending, word(8), word(40), word(48), word(24), word(28) & 0xFFFF
        );
    }

    /// Take back the send buffers the chip has sent.
    fn reclaim(&mut self) {
        while self.tx_pending > 0 {
            let oldest = (self.tx.next + TX_COUNT - self.tx_pending) % TX_COUNT;
            if self.tx.state(oldest) & OWNED_BY_CHIP != 0 {
                break;
            }
            self.tx_pending -= 1;
        }
    }

    /// Every frame received since last time, copied out; the buffers go
    /// back to the chip.
    pub fn receive(&mut self) -> Vec<Vec<u8>> {
        let came_up = self.link.watch(self.read_link());
        if came_up {
            self.notes.due = Some((crate::time::uptime_nanos() / 1_000_000_000 + 15, 5));
        }
        if came_up && self.version != Version::Plus {
            // To see what's wrong from a photo, if nothing comes.
            let r = self.registers;
            crate::serial_println!(
                "[net]   {}: command {:02x} MCU {:02x} MISC {:x} TX {:x} RX {:x} C+ {:x}",
                self.model, r.read8(COMMAND), r.read8(MCU), r.read32(MISC), r.read32(TX_CONFIG), r.read32(RX_CONFIG), r.read16(CPLUS_COMMAND)
            );
        }
        self.log_counters();
        let (errors, length_bits) = match self.version {
            Version::Plus => (1 << 20 | 1 << 22, 0x1FFF),
            _ => (1 << 21, 0x3FFF),
        };
        let mut frames = Vec::new();
        // At most a ringful, so a flood can't keep this going.
        for _ in 0..RX_COUNT {
            let index = self.rx.next;
            let state = self.rx.state(index);
            if state & OWNED_BY_CHIP != 0 {
                break;
            }
            let length = (state & length_bits) as usize;
            // One in pieces was too long for its buffer.
            if state & errors == 0 && state & WHOLE_FRAME == WHOLE_FRAME && (CHECKSUM + 14..=BUFFER_SIZE as usize).contains(&length) {
                let data = unsafe { core::slice::from_raw_parts(virt(self.rx.buffers[index]), length - CHECKSUM) };
                let data = data.to_vec();
                if self.version != Version::Plus {
                    self.judge(index, state, &data);
                }
                self.notes.frame(&data);
                frames.push(data);
            }
            self.rx.give_empty(index, WAYS[self.way].size);
            self.rx.advance();
        }
        if self.version != Version::Plus && self.junk >= JUNK_MAX && self.way + 1 < WAYS.len() {
            self.next_way();
        }
        self.reclaim();
        if self.tx_pending > 0 {
            // It can miss being told while it's still busy: tell it again.
            self.ring_bell();
        }
        // `interrupt` turned them off. If something has come since, this
        // brings the next at once.
        self.registers.write16(INTERRUPT_MASK, INTERRUPTS);
        frames
    }
}

/// Take the chip over from whatever had it: the firmware, or the chip's own
/// (that keeps watch for a packet that's to wake the PC).
fn take_over(r: Registers) {
    r.write32(MISC, r.read32(MISC) | RX_GATE);
    pause_micros(2000);
    r.wait(5000, |r| r.read32(TX_CONFIG) & 1 << 11 != 0);
    r.wait(5000, |r| r.read8(MCU) & MCU_EMPTY == MCU_EMPTY);
    r.change8(COMMAND, COMMAND_RUN, 0);
    pause_micros(1000);
    r.change8(MCU, MCU_OUT_OF_BAND, 0);
    // Have it make its lists of free buffers again.
    r.mac_change(0xE8DE, 1 << 14, 0);
    r.wait(5000, |r| r.read8(MCU) & MCU_LISTS_READY != 0);
    r.mac_change(0xE8DE, 0, 1 << 15);
    if !r.wait(5000, |r| r.read8(MCU) & MCU_LISTS_READY != 0) {
        crate::serial_println!("[net]   the chip's buffers aren't ready");
    }
}

/// The address it was made with.
fn own_address(r: Registers, version: Version) -> Option<[u8; 6]> {
    let usable = |mac: &[u8; 6]| *mac != [0; 6] && mac[0] & 1 == 0;
    let join = |low: u32, high: u32| {
        let ([a, b, c, d], [e, f, ..]) = (low.to_le_bytes(), high.to_le_bytes());
        [a, b, c, d, e, f]
    };
    let backup = if version == Version::Plus { None } else { r.eri_read(0xE0).zip(r.eri_read(0xE4)) };
    backup
        .map(|(low, high)| join(low, high))
        .filter(usable)
        .or_else(|| Some(join(r.read32(MAC), r.read32(MAC + 4))).filter(usable))
}

/// Set the PHY up, and have it agree on a speed with the other end.
fn start_phy(r: Registers, version: Version) {
    if version == Version::G {
        r.eri_change(0x1A8, 0, 0xFC00_0000); // its power
    }
    // Awake.
    r.phy_change(standard(0), 1 << 11, 0);
    pause_micros(20_000);
    match (r.phy_read(standard(2)), r.phy_read(standard(3))) {
        (Some(high), Some(low)) if high != 0xFFFF && high != 0 => {
            crate::serial_println!("[net]   its PHY is {:04x}{:04x}", high, low);
        }
        _ => {
            crate::serial_println!("[net]   its PHY doesn't answer");
            return;
        }
    }
    if version == Version::H {
        // How it adjusts itself to the cable.
        r.phy_parameter(0x808A, 0x3F, 0x0A);
        r.phy_parameter(0x0811, 0, 0x0800);
        r.phy_change(paged(0xA42, 0x16), 0, 1 << 1);
        // Gigabit's clock at 10 Mb/s too.
        r.phy_change(paged(0xA44, 0x11), 0, 1 << 11);
        // An offset measured when it was made.
        r.mac_write(0xDD02, 0x807D);
        let (sign, bits) = (r.mac_read(0xDD02), r.mac_read(0xDD00));
        let offset = bits >> 1 & 0x7FF8 | bits & 7 | (sign >> 7 & 1) << 15;
        if offset != 0xFFFF {
            r.phy_write(paged(0xBCF, 0x16), offset);
        }
        if let Some(level) = r.phy_read(paged(0xBCD, 0x16)) {
            r.phy_write(paged(0xBCD, 0x17), (level & 0xF).saturating_sub(3) * 0x1111);
        }
        r.phy_change(paged(0xA44, 0x11), 1 << 7, 0);
        r.phy_change(paged(0xA43, 0x10), 1 << 0, 0);
    }
    // No sleeping when the cable's out, and no Energy-Efficient Ethernet.
    r.phy_change(paged(0xA43, 0x10), 1 << 2, 0);
    r.phy_write(0xA5D0, 0);
    r.eri_change(0x1B0, 0b11, 0);
    r.change8(EEE_LED, 0b111, 0);

    r.phy_write(standard(0), 1 << 15);
    if !r.wait(600_000, |r| r.phy_read(standard(0)).is_some_and(|control| control & 1 << 15 == 0)) {
        crate::serial_println!("[net]   its PHY doesn't come out of its reset");
    }
    // Offer every speed but gigabit half duplex, and no pausing.
    r.phy_write(standard(4), 0x01E1);
    r.phy_change(standard(9), 1 << 8, 1 << 9);
    r.phy_write(standard(0), 1 << 12 | 1 << 9);
}

/// What each version wants set in the MAC.
fn settings(r: Registers, version: Version) {
    // No naps on the bus: they've been known to hang the chip.
    if version == Version::H {
        r.mac_change(0xE092, 0xFF, 0);
    }
    r.change8(CONFIG2, 1 << 7, 0);
    r.change8(CONFIG5, 1 << 0, 0);
    r.write8(TX_MAX_SIZE, 0x27);

    // (register, bits to clear, bits to set)
    let lanes: &[(u32, u16, u16)] = match version {
        Version::Plus => &[],
        Version::G => &[(0x00, 0x0008, 0), (0x0C, 0x3FF0, 0x0820), (0x1E, 0, 0x0001), (0x19, 0x8000, 0)],
        Version::Gu => &[
            (0x00, 0x0008, 0), (0x0C, 0x3FF0, 0x0820), (0x19, 0xFFFF, 0x7C00), (0x1E, 0xFFFF, 0x20EB), (0x0D, 0xFFFF, 0x1666),
            (0x00, 0xFFFF, 0x10A3), (0x06, 0xFFFF, 0xF050), (0x04, 0, 0x0010), (0x1D, 0x4000, 0),
        ],
        Version::H => &[
            (0x1E, 0x0800, 0x0001), (0x1D, 0, 0x0800), (0x05, 0xFFFF, 0x2089), (0x06, 0xFFFF, 0x5881),
            (0x04, 0xFFFF, 0x854A), (0x01, 0xFFFF, 0x068B),
        ],
    };
    for &(at, clear, set) in lanes {
        r.ephy_change(at, clear, set);
    }

    // How its memory is shared between receiving and sending, and when to
    // ask the other end to pause.
    r.eri_write(0xC8, 0xF, 0x0008_0002);
    r.eri_write(0xE8, 0xF, 0x0010_0006);
    r.eri_write(0xCC, 0x1, 0x38);
    r.eri_write(0xD0, 0x1, 0x48);
    // Restart its filter.
    r.eri_change(0xDC, 1, 0);
    r.eri_change(0xDC, 0, 1);
    if version == Version::H {
        r.eri_change(0xDC, 0, 0x1C);
        r.eri_write(0x5F0, 0x3, 0x4F87);
    } else {
        r.eri_write(0x2F8, 0x3, 0x1D8F);
    }
    // Let frames in again (see `take_over`).
    r.write32(MISC, r.read32(MISC) & !RX_GATE);
    r.eri_write(0xC0, 0x3, 0);
    r.eri_write(0xB8, 0x3, 0);
    if version == Version::H {
        // More that would turn parts of it off.
        r.change8(POWER, 1 << 6 | 1 << 7, 0);
        r.change8(MISC_1, 1 << 6, 0);
    } else {
        r.eri_change(0x2FC, 0x06, 0x01);
    }
    r.eri_change(0x1B0, 1 << 12, 0);
    r.change8(CONFIG3, 1 << 1, 0);

    if version == Version::H {
        // How many of its own ticks a millisecond has, as it measured.
        let measured = r.phy_read(paged(0xC42, 0x13)).unwrap_or(0) & 0x3FFF;
        if measured > 0 {
            r.mac_change(0xD412, 0x0FFF, (16_000_000 / measured as u32) as u16 & 0x0FFF);
        }
        r.mac_change(0xE056, 0x00F0, 0);
        r.mac_change(0xE052, 0x6000, 0x8008);
        r.mac_change(0xE0D6, 0x01FF, 0x017F);
        r.mac_change(0xD420, 0x0FFF, 0x047F);
        r.mac_write(0xE63E, 1);
        r.mac_write(0xE63E, 0);
        r.mac_write(0xC094, 0);
        r.mac_write(0xC09E, 0);
    }
}

/// From the interrupt handler for line `irq`: whether it was the chip's.
/// Takes no locks and touches no heap. It's quiet from here until
/// `receive` has looked: a message is only sent when there's something to
/// tell and there wasn't before, so one could be missed otherwise.
pub fn interrupt(irq: u8) -> bool {
    let base = REGISTERS.load(Ordering::Relaxed);
    if base == 0 || IRQ_LINE.load(Ordering::Relaxed) != irq {
        return false;
    }
    let registers = Registers(base);
    let status = registers.read16(INTERRUPT_STATUS);
    if status == 0xFFFF || status & INTERRUPTS == 0 {
        return false;
    }
    registers.write16(INTERRUPT_MASK, 0);
    registers.write16(INTERRUPT_STATUS, status);
    true
}
