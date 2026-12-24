// ============================================================
// pci.rs
// The PCI bus: finding the devices on it and reading and writing their
// configuration space, through the two I/O ports every PC has for it
// (configuration mechanism #1, as Linux's arch/x86/pci/direct.c uses
// first): write the address of a 32-bit register to 0xCF8, then read or
// write it at 0xCFC.
//
// Devices are found the simple way, by trying every bus, slot and
// function, rather than walking bridges: QEMU's machine has only bus 0
// populated, and an empty slot answers 0xFFFF as its vendor at once.
// ============================================================

use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;
use x86_64::instructions::port::Port;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;

// Registers in the configuration header (offsets in bytes).
const VENDOR_ID: u8 = 0x00;
const DEVICE_ID: u8 = 0x02;
const COMMAND: u8 = 0x04;
const REVISION: u8 = 0x08;
const HEADER_TYPE: u8 = 0x0E;
const BAR0: u8 = 0x10;
/// In a bridge: the bus it's on, the one behind it, and the last behind it.
const BRIDGE_BUSES: u8 = 0x18;
const SUBSYSTEM_ID: u8 = 0x2E;
const CAPABILITIES: u8 = 0x34;
const INTERRUPT_LINE: u8 = 0x3C;

// Command register bits.
pub const COMMAND_IO: u16 = 1 << 0;
pub const COMMAND_MEMORY: u16 = 1 << 1;
pub const COMMAND_BUS_MASTER: u16 = 1 << 2;
/// Don't use the interrupt line.
pub const COMMAND_NO_LINE: u16 = 1 << 10;

// Kinds of capability.
const CAPABILITY_POWER: u8 = 0x01;
pub const CAPABILITY_MSI: u8 = 0x05;
const CAPABILITY_EXPRESS: u8 = 0x10;

/// The two ports are one address register and one data register: a read
/// is two port accesses that mustn't be split by another.
static LOCK: Mutex<()> = Mutex::new(());

/// One function of a device on the bus.
#[derive(Clone, Copy, Debug)]
pub struct Device {
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    /// Which standard interface it has, for some subclasses.
    pub interface: u8,
    pub subsystem: u16,
    /// The legacy interrupt line (IRQ 0-15) the firmware routed its INTx
    /// pin to; 0xFF if none.
    pub irq_line: u8,
}

fn address(bus: u8, slot: u8, function: u8, offset: u8) -> u32 {
    0x8000_0000 | (bus as u32) << 16 | (slot as u32) << 11 | (function as u32) << 8 | (offset as u32 & 0xFC)
}

/// The 32-bit register at `offset` (rounded down to 4).
pub fn read32(bus: u8, slot: u8, function: u8, offset: u8) -> u32 {
    without_interrupts(|| {
        let _guard = LOCK.lock();
        unsafe {
            Port::<u32>::new(CONFIG_ADDRESS).write(address(bus, slot, function, offset));
            Port::<u32>::new(CONFIG_DATA).read()
        }
    })
}

pub fn write32(bus: u8, slot: u8, function: u8, offset: u8, value: u32) {
    without_interrupts(|| {
        let _guard = LOCK.lock();
        unsafe {
            Port::<u32>::new(CONFIG_ADDRESS).write(address(bus, slot, function, offset));
            Port::<u32>::new(CONFIG_DATA).write(value);
        }
    })
}

pub fn read16(bus: u8, slot: u8, function: u8, offset: u8) -> u16 {
    (read32(bus, slot, function, offset) >> ((offset & 2) * 8)) as u16
}

pub fn read8(bus: u8, slot: u8, function: u8, offset: u8) -> u8 {
    (read32(bus, slot, function, offset) >> ((offset & 3) * 8)) as u8
}

fn probe(bus: u8, slot: u8, function: u8) -> Option<Device> {
    let vendor = read16(bus, slot, function, VENDOR_ID);
    if vendor == 0xFFFF {
        return None;
    }
    let class_word = read32(bus, slot, function, REVISION);
    Some(Device {
        bus,
        slot,
        function,
        vendor,
        device: read16(bus, slot, function, DEVICE_ID),
        class: (class_word >> 24) as u8,
        subclass: (class_word >> 16) as u8,
        interface: (class_word >> 8) as u8,
        subsystem: read16(bus, slot, function, SUBSYSTEM_ID),
        irq_line: read8(bus, slot, function, INTERRUPT_LINE),
    })
}

/// The bridge that `bus` is behind; none for one that isn't behind any.
fn bridge_to(bus: u8) -> Option<(u8, u8, u8)> {
    // A bridge is on a bus with a lower number than the one behind it.
    for on in 0..bus {
        for slot in 0..32 {
            if read16(on, slot, 0, VENDOR_ID) == 0xFFFF {
                continue;
            }
            let functions = if read8(on, slot, 0, HEADER_TYPE) & 0x80 != 0 { 8 } else { 1 };
            for function in 0..functions {
                if read16(on, slot, function, VENDOR_ID) != 0xFFFF
                    && read8(on, slot, function, HEADER_TYPE) & 0x7F == 1
                    && read8(on, slot, function, BRIDGE_BUSES + 1) == bus
                {
                    return Some((on, slot, function));
                }
            }
        }
    }
    None
}

/// Have the bridges between `bus` and memory pass on what devices ask of
/// memory. The firmware may have done so only for what it used itself.
fn open_bridges(mut bus: u8) {
    while let Some((on, slot, function)) = bridge_to(bus) {
        let command = read16(on, slot, function, COMMAND);
        if command & COMMAND_BUS_MASTER == 0 {
            // (The status register, above, isn't cleared by zeroes.)
            write32(on, slot, function, COMMAND, (command | COMMAND_BUS_MASTER) as u32);
            crate::serial_println!(
                "[pci]   bridge {:02x}:{:02x}.{} kept bus {:02x} from memory (command {:04x}): opened",
                on, slot, function, bus, command
            );
        }
        bus = on;
    }
}

/// Every device function on the bus.
pub fn scan() -> Vec<Device> {
    let mut found = Vec::new();
    for bus in 0..=255u8 {
        for slot in 0..32u8 {
            let Some(first) = probe(bus, slot, 0) else { continue };
            found.push(first);
            // Bit 7 of the header type: a multi-function device, whose
            // functions 1-7 may be there too.
            if read8(bus, slot, 0, HEADER_TYPE) & 0x80 != 0 {
                for function in 1..8 {
                    if let Some(device) = probe(bus, slot, function) {
                        found.push(device);
                    }
                }
            }
        }
    }
    found
}

impl Device {
    pub fn read32(&self, offset: u8) -> u32 {
        read32(self.bus, self.slot, self.function, offset)
    }
    pub fn read16(&self, offset: u8) -> u16 {
        read16(self.bus, self.slot, self.function, offset)
    }
    pub fn write32(&self, offset: u8, value: u32) {
        write32(self.bus, self.slot, self.function, offset, value);
    }

    /// Where its capability of this kind is, in its configuration space.
    pub fn capability(&self, kind: u8) -> Option<u8> {
        const HAS_LIST: u32 = 1 << 20; // (of the status register's half)
        if self.read32(COMMAND) & HAS_LIST == 0 {
            return None;
        }
        let mut at = self.read32(CAPABILITIES) as u8 & !3;
        // No more than fit, in case the list goes round.
        for _ in 0..48 {
            if at < 0x40 {
                return None;
            }
            let word = self.read32(at);
            if word as u8 == kind {
                return Some(at);
            }
            at = (word >> 8) as u8 & !3;
        }
        None
    }

    /// Have it leave out two hints about what it writes to memory: that the
    /// caches needn't be looked at, and that the order doesn't matter.
    pub fn no_hints(&self) {
        let Some(at) = self.capability(CAPABILITY_EXPRESS) else { return };
        let control = self.read32(at + 8) & 0xFFFF;
        self.write32(at + 8, control & !(1 << 11 | 1 << 4));
    }

    /// Keep its PCI Express link awake: no naps between uses (ASPM), and no
    /// turning its clock off. Some devices hang over them.
    pub fn no_link_naps(&self) {
        let Some(at) = self.capability(CAPABILITY_EXPRESS) else { return };
        // The link's control register; its status, above, isn't written.
        let control = self.read32(at + 0x10) & 0xFFFF;
        self.write32(at + 0x10, control & !(0b11 | 1 << 8));
    }

    /// Have it not interrupt by message, whatever ran before asked of it.
    pub fn no_messages(&self) {
        let Some(at) = self.capability(CAPABILITY_MSI) else { return };
        let word = self.read32(at);
        self.write32(at, word & !(1 << 16));
    }

    /// Make sure it has full power: whatever ran before may have put it to
    /// sleep. Waking can cost it its addresses, so they're put back.
    pub fn power_on(&self) {
        let Some(at) = self.capability(CAPABILITY_POWER) else { return };
        let state = self.read32(at + 4);
        if state & 3 == 0 {
            return;
        }
        let bars: [u32; 6] = core::array::from_fn(|index| self.bar(index as u8));
        // (Bit 15 is cleared by writing it as 1: leave that.)
        self.write32(at + 4, state & !(3 | 1 << 15));
        let until = crate::time::uptime_nanos() + 10_000_000;
        while crate::time::uptime_nanos() < until {
            core::hint::spin_loop();
        }
        for (index, bar) in bars.into_iter().enumerate() {
            self.write32(BAR0 + index as u8 * 4, bar);
        }
    }

    /// Base address register `index` (0-5), as it reads.
    pub fn bar(&self, index: u8) -> u32 {
        read32(self.bus, self.slot, self.function, BAR0 + index * 4)
    }

    /// Where the memory that base address register `index` describes is,
    /// if it's memory and has been given a place.
    pub fn memory_bar(&self, index: u8) -> Option<u64> {
        let low = self.bar(index);
        if low & 1 != 0 {
            return None; // I/O ports
        }
        // Bits 1-2 being 2: a 64-bit address, the rest in the next one.
        let high = if low >> 1 & 3 == 2 { self.bar(index + 1) } else { 0 };
        let address = (high as u64) << 32 | (low & !0xF) as u64;
        (address != 0).then_some(address)
    }

    /// How much memory base address register `index` describes: the address
    /// bits that can't be set, when all are tried. The device doesn't answer
    /// to its addresses meanwhile.
    pub fn bar_size(&self, index: u8) -> u64 {
        without_interrupts(|| {
            let at = BAR0 + index * 4;
            let command = read16(self.bus, self.slot, self.function, COMMAND);
            write32(self.bus, self.slot, self.function, COMMAND, (command & !(COMMAND_IO | COMMAND_MEMORY)) as u32);
            let address = self.bar(index);
            write32(self.bus, self.slot, self.function, at, !0);
            let mask = self.bar(index) & !0xF;
            write32(self.bus, self.slot, self.function, at, address);
            write32(self.bus, self.slot, self.function, COMMAND, command as u32);
            if mask == 0 { 0 } else { !mask as u64 + 1 }
        })
    }

    /// Its command and status registers, for saying what went wrong: in the
    /// status, bit 13 is a request that nothing took, and bit 12 one that
    /// was refused.
    pub fn command_and_status(&self) -> (u16, u16) {
        let word = self.read32(COMMAND);
        (word as u16, (word >> 16) as u16)
    }

    /// Which errors a PCI Express device has seen: correctable, not fatal,
    /// fatal, a request it doesn't know (bits 0-3).
    pub fn express_status(&self) -> u16 {
        self.capability(CAPABILITY_EXPRESS).map_or(0, |at| (self.read32(at + 8) >> 16) as u16)
    }

    /// Turn on the command register's `bits` (I/O decoding, memory
    /// decoding, bus mastering for DMA, which the bridges on the way have
    /// to allow too).
    pub fn enable(&self, bits: u16) {
        if bits & COMMAND_BUS_MASTER != 0 {
            open_bridges(self.bus);
        }
        let word = read32(self.bus, self.slot, self.function, COMMAND);
        // The status register shares the word: writing its bits back as 1
        // would clear them, so write 0 there.
        let command = (word as u16) | bits;
        write32(self.bus, self.slot, self.function, COMMAND, command as u32);
    }
}
