// ============================================================
// net/e1000.rs
// Intel's gigabit wired cards: the 8254x family (the "e1000", which QEMU,
// VirtualBox and VMware all imitate) and its PCI Express successors the
// 82574 and 82583 (the "e1000e"), and the I219 built into PCs' chipsets,
// with the help of net/pch.rs. Register names and bits are the ones in
// Intel's Software Developer's Manuals; Linux's drivers for them were
// read as reference only.
//
// The registers are memory (BAR 0). Sending and receiving each have a ring
// of 16-byte descriptors in memory the card reads and writes by DMA, and
// two registers: the head, which the card moves, and the tail, which the
// driver moves. The card owns the descriptors from head up to, not
// including, the tail, and sets "done" in each one it finishes with. This
// uses the oldest ("legacy") descriptor layout, which all of them know.
//
// The card interrupts by message (src/apic.rs) if it can, and otherwise on
// its INTx line, as net/virtio_net.rs's does; reading the cause register
// (ICR) acknowledges it.
// ============================================================

use super::pch::{Link, Pch};
use crate::interrupts::{MESSAGE_LINE, MESSAGE_VECTOR};
use crate::memory;
use crate::pci;
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicU64, AtomicU8, Ordering};

const VENDOR_INTEL: u16 = 0x8086;

/// The cards this drives.
const DEVICES: &[(u16, &str)] = &[
    (0x1008, "82544EI"), (0x100C, "82544GC"), (0x100D, "82544GC"),
    (0x100E, "82540EM"), (0x1015, "82540EM"), (0x1016, "82540EP"), (0x1017, "82540EP"), (0x101E, "82540EP"),
    (0x100F, "82545EM"), (0x1026, "82545GM"), (0x1010, "82546EB"), (0x1079, "82546GB"),
    (0x1013, "82541EI"), (0x1018, "82541EI"), (0x1076, "82541GI"), (0x1077, "82541GI"), (0x1078, "82541ER"),
    (0x107C, "82541PI"), (0x1019, "82547EI"), (0x101A, "82547EI"), (0x1075, "82547GI"),
    (0x10D3, "82574L"), (0x10F6, "82574LA"), (0x150C, "82583V"),
];

/// The I219 of the 100 and 200 series chipsets and their laptops' (6th and
/// 7th generation Core, some 8th), which net/pch.rs knows. The I217 and
/// I218 before it, and the later I219s, each have oddities of their own.
const PCH_DEVICES: &[(u16, &str)] = &[
    (0x156F, "I219-LM"), (0x15B7, "I219-LM"), (0x15B9, "I219-LM"), (0x15D7, "I219-LM"), (0x15E3, "I219-LM"),
    (0x1570, "I219-V"), (0x15B8, "I219-V"), (0x15D8, "I219-V"), (0x15D6, "I219-V"),
];

// Registers, offsets into BAR 0.
const CTRL: u64 = 0x0000;
const STATUS: u64 = 0x0008;
const ICR: u64 = 0x00C0;
const IMS: u64 = 0x00D0;
const IMC: u64 = 0x00D8;
const RCTL: u64 = 0x0100;
const TCTL: u64 = 0x0400;
const TIPG: u64 = 0x0410;
/// The receive ring's, and the send ring's: base (low, high), length, head,
/// tail.
const RX_RING: u64 = 0x2800;
const TX_RING: u64 = 0x3800;
const RING_LENGTH: u64 = 0x08;
const RING_HEAD: u64 = 0x10;
const RING_TAIL: u64 = 0x18;
const TXDCTL: u64 = 0x3828;
/// The multicast table, 128 words, and the first address filter.
const MTA: u64 = 0x5200;
const RAL0: u64 = 0x5400;
const RAH0: u64 = 0x5404;

const CTRL_LRST: u32 = 1 << 3;
const CTRL_ASDE: u32 = 1 << 5;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_ILOS: u32 = 1 << 7;
const CTRL_FRCSPD: u32 = 1 << 11;
const CTRL_FRCDPX: u32 = 1 << 12;
const CTRL_RST: u32 = 1 << 26;
const CTRL_VME: u32 = 1 << 30;
const CTRL_PHY_RST: u32 = 1 << 31;
const STATUS_LU: u32 = 1 << 1;
/// Link changed, receive sequence error, ring nearly empty, ring overrun,
/// received.
const INTERRUPTS: u32 = 1 << 2 | 1 << 3 | 1 << 4 | 1 << 6 | 1 << 7;
/// On; everything addressed to anyone (as virtio-net gives it: the network
/// code sorts out what's Velora's); broadcasts; without the checksum at the
/// end. Buffers are 2048 bytes, which is 0.
const RCTL_VALUE: u32 = 1 << 1 | 1 << 3 | 1 << 4 | 1 << 15 | 1 << 26;
/// On, padding short frames, with the usual collision settings.
const TCTL_VALUE: u32 = 1 << 1 | 1 << 3 | 0x0F << 4 | 0x40 << 12 | 1 << 24;
/// The gaps between frames, for copper.
const TIPG_VALUE: u32 = 8 | 8 << 10 | 6 << 20;

const RX_DONE: u8 = 1 << 0;
const RX_END: u8 = 1 << 1;
/// Bad checksum, symbol, sequence, carrier or data error.
const RX_ERRORS: u8 = 0x97;
const TX_DONE: u8 = 1 << 0;
/// The end of the frame, add its checksum, and say when it's sent.
const TX_COMMAND: u8 = 1 << 0 | 1 << 1 | 1 << 3;

/// Ring sizes: multiples of 8, and at most 256 fit the page each ring has.
const RX_COUNT: usize = 128;
const TX_COUNT: usize = 32;
const RX_ROOM: u64 = 2048;
/// The largest frame with a 1500-byte MTU.
const FRAME_MAX: usize = 1514;

/// Where the registers are and the interrupt line, for the interrupt
/// handler: 0 and 0xFF when there's no card.
static REGISTERS: AtomicU64 = AtomicU64::new(0);
static IRQ_LINE: AtomicU8 = AtomicU8::new(0xFF);

fn virt(phys: u64) -> *mut u8 {
    (memory::physical_memory_offset().as_u64() + phys) as *mut u8
}

/// The registers, by where they start.
#[derive(Clone, Copy)]
pub(super) struct Registers(u64);

impl Registers {
    pub(super) fn read(self, at: u64) -> u32 {
        unsafe { core::ptr::read_volatile((self.0 + at) as *const u32) }
    }
    pub(super) fn write(self, at: u64, value: u32) {
        unsafe { core::ptr::write_volatile((self.0 + at) as *mut u32, value) }
    }
}

/// A descriptor. `status` is the card's to write.
#[repr(C)]
#[derive(Clone, Copy)]
struct Descriptor {
    address: u64,
    length: u16,
    /// Received: a checksum. Sent: where to put one (nowhere), then the
    /// command.
    middle: [u8; 2],
    status: u8,
    errors: u8,
    special: u16,
}

/// A ring: its descriptors, and the next one to look at.
struct Ring {
    base: *mut Descriptor,
    count: usize,
    next: usize,
}

// Only reached through the card's lock.
unsafe impl Send for Ring {}

impl Ring {
    /// A ring of `count` descriptors, all zero, told to the card at `at`.
    fn new(registers: Registers, at: u64, count: usize) -> Option<Ring> {
        let phys = memory::allocate_contiguous(1)?.start_address().as_u64();
        unsafe { core::ptr::write_bytes(virt(phys), 0, 4096) };
        registers.write(at, phys as u32);
        registers.write(at + 4, (phys >> 32) as u32);
        registers.write(at + RING_LENGTH, (count * 16) as u32);
        registers.write(at + RING_HEAD, 0);
        registers.write(at + RING_TAIL, 0);
        Some(Ring { base: virt(phys) as *mut Descriptor, count, next: 0 })
    }

    fn get(&self, index: usize) -> Descriptor {
        unsafe { core::ptr::read_volatile(self.base.add(index)) }
    }
    fn set(&mut self, index: usize, descriptor: Descriptor) {
        unsafe { core::ptr::write_volatile(self.base.add(index), descriptor) }
    }
    /// The card's word on descriptor `index`, before anything else in it.
    fn status(&self, index: usize) -> u8 {
        let status = unsafe { core::ptr::read_volatile(&raw const (*self.base.add(index)).status) };
        fence(Ordering::SeqCst);
        status
    }
}

pub struct E1000 {
    registers: Registers,
    rx: Ring,
    tx: Ring,
    /// Physical addresses of the buffers, one for each descriptor.
    rx_buffers: Vec<u64>,
    tx_buffers: Vec<u64>,
    /// Descriptors given to the card and not seen done yet.
    tx_pending: usize,
    /// The link, when last looked at.
    link: Link,
    pch: Option<Pch>,
    pub mac: [u8; 6],
    pub model: &'static str,
}

pub(super) fn pause(milliseconds: u64) {
    pause_micros(milliseconds * 1000);
}

pub(super) fn pause_micros(microseconds: u64) {
    let until = crate::time::uptime_nanos() + microseconds * 1000;
    while crate::time::uptime_nanos() < until {
        core::hint::spin_loop();
    }
}

impl E1000 {
    /// Find a card and start it: reset it, read its address, give it its
    /// rings and turn it on.
    pub fn probe(devices: &[pci::Device]) -> Option<E1000> {
        let (device, model) = devices.iter().find_map(|d| {
            let known = DEVICES.iter().chain(PCH_DEVICES).find(|(id, _)| d.vendor == VENDOR_INTEL && d.device == *id)?;
            Some((d, known.1))
        })?;
        device.power_on();
        let phys = device.memory_bar(0)?;
        let Some(base) = memory::device_memory(phys, 0x20000) else {
            crate::serial_println!("[net]   Intel {}: its registers at {:#x} can't be reached", model, phys);
            return None;
        };
        let registers = Registers(base);
        let pch = PCH_DEVICES.iter().any(|(id, _)| *id == device.device).then(|| Pch::new(registers));
        device.enable(pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER);

        // Quiet first: no interrupts, nothing coming or going.
        registers.write(IMC, !0);
        registers.write(RCTL, 0);
        registers.write(TCTL, 0);
        registers.read(STATUS); // (makes the writes arrive)
        pause(10);
        if let Some(pch) = pch {
            if device.read16(0xE4) & 1 << 8 != 0 {
                // An erratum: a reset may not get it going again.
                crate::serial_println!("[net]   {}: it was left with work in its rings", model);
            }
            match pch.wake() {
                Some(id) => { crate::serial_println!("[net]   {}: its PHY is {:08x}", model, id); }
                None => { crate::serial_println!("[net]   {}: its PHY doesn't answer", model); }
            }
            pch.reset(CTRL_RST, CTRL_PHY_RST);
        } else {
            registers.write(CTRL, registers.read(CTRL) | CTRL_RST);
            // Not touched for a moment, then until its settings are loaded.
            pause(20);
        }
        registers.write(IMC, !0);
        registers.read(ICR);

        // The reset loaded its address from its EEPROM into the filter.
        let (low, high) = (registers.read(RAL0), registers.read(RAH0));
        let [a, b, c, d] = low.to_le_bytes();
        let [e, f, ..] = high.to_le_bytes();
        let mac = [a, b, c, d, e, f];
        if mac == [0; 6] || mac[0] & 1 != 0 {
            crate::serial_println!("[net]   Intel {}: no address of its own", model);
            return None;
        }

        // Set the link up, at whatever speed the two ends agree on.
        // (The PCH's PHY tells it the speed: nothing to detect.)
        let control = registers.read(CTRL) & !CTRL_ASDE | CTRL_SLU | if pch.is_none() { CTRL_ASDE } else { 0 };
        registers.write(CTRL, control & !(CTRL_LRST | CTRL_ILOS | CTRL_FRCSPD | CTRL_FRCDPX | CTRL_VME | CTRL_PHY_RST));
        // The PCH has 32 words, and other registers after them.
        for word in 0..if pch.is_some() { 32 } else { 128 } {
            registers.write(MTA + 4 * word, 0);
        }

        let mut card = E1000 {
            registers,
            rx: Ring::new(registers, RX_RING, RX_COUNT)?,
            tx: Ring::new(registers, TX_RING, TX_COUNT)?,
            rx_buffers: Vec::new(),
            tx_buffers: Vec::new(),
            tx_pending: 0,
            link: Link { up: false, speed: 0, full: false },
            pch,
            mac,
            model,
        };
        // Two buffers to a page.
        for _ in 0..RX_COUNT / 2 {
            let page = memory::allocate_contiguous(1)?.start_address().as_u64();
            card.rx_buffers.extend([page, page + RX_ROOM]);
        }
        for _ in 0..TX_COUNT / 2 {
            let page = memory::allocate_contiguous(1)?.start_address().as_u64();
            card.tx_buffers.extend([page, page + RX_ROOM]);
        }
        for index in 0..RX_COUNT {
            card.offer(index);
        }
        if matches!(device.device, 0x10D3 | 0x10F6 | 0x150C) {
            // The PCI Express ones need telling to count by descriptor.
            registers.write(TXDCTL, registers.read(TXDCTL) | 1 << 22);
        }
        if let Some(pch) = pch {
            pch.start();
        }
        registers.write(TIPG, TIPG_VALUE);
        registers.write(TCTL, TCTL_VALUE);
        registers.write(RCTL, RCTL_VALUE);
        fence(Ordering::SeqCst);
        // All but one: head and tail equal means the card has none.
        registers.write(RX_RING + RING_TAIL, RX_COUNT as u32 - 1);

        REGISTERS.store(base, Ordering::SeqCst);
        let by_message = crate::apic::message_interrupts(device, MESSAGE_VECTOR);
        IRQ_LINE.store(if by_message { MESSAGE_LINE } else { device.irq_line }, Ordering::SeqCst);
        registers.write(IMS, INTERRUPTS);
        Some(card)
    }

    /// Make receive descriptor `index` ready to be filled.
    fn offer(&mut self, index: usize) {
        let address = self.rx_buffers[index];
        self.rx.set(index, Descriptor { address, length: 0, middle: [0; 2], status: 0, errors: 0, special: 0 });
    }

    pub fn irq_line(&self) -> u8 {
        IRQ_LINE.load(Ordering::SeqCst)
    }

    pub fn link_up(&self) -> bool {
        self.registers.read(STATUS) & STATUS_LU != 0
    }

    /// Notice a link that came up, went down or changed its speed.
    fn watch_link(&mut self) {
        let link = Link::read(self.registers);
        if link == self.link || !link.up && !self.link.up {
            return;
        }
        self.link = link;
        if !link.up {
            crate::serial_println!("[net]   the link is down");
            return;
        }
        if let Some(pch) = self.pch {
            pch.link_changed(link);
        }
        crate::serial_println!("[net]   the link is up: {} Mb/s, {} duplex", link.speed, if link.full { "full" } else { "half" });
    }

    /// Send one Ethernet frame. False if every send buffer is still the
    /// card's, or the frame is too big.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.reclaim();
        if frame.len() > FRAME_MAX || self.tx_pending >= TX_COUNT - 1 {
            return false;
        }
        let index = self.tx.next;
        let address = self.tx_buffers[index];
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), virt(address), frame.len()) };
        let length = frame.len() as u16;
        self.tx.set(index, Descriptor { address, length, middle: [0, TX_COMMAND], status: 0, errors: 0, special: 0 });
        self.tx.next = (index + 1) % self.tx.count;
        self.tx_pending += 1;
        // The descriptor before the tail that hands it over.
        fence(Ordering::SeqCst);
        self.registers.write(TX_RING + RING_TAIL, self.tx.next as u32);
        true
    }

    /// Take back the send buffers the card has sent.
    fn reclaim(&mut self) {
        while self.tx_pending > 0 {
            let oldest = (self.tx.next + self.tx.count - self.tx_pending) % self.tx.count;
            if self.tx.status(oldest) & TX_DONE == 0 {
                break;
            }
            self.tx_pending -= 1;
        }
    }

    /// Every frame received since last time, copied out; the buffers go
    /// back to the card.
    pub fn receive(&mut self) -> Vec<Vec<u8>> {
        self.watch_link();
        let mut frames = Vec::new();
        // At most a ringful, so a flood can't keep this going.
        for _ in 0..self.rx.count {
            let index = self.rx.next;
            let status = self.rx.status(index);
            if status & RX_DONE == 0 {
                break;
            }
            let done = self.rx.get(index);
            if status & RX_END != 0 && done.errors & RX_ERRORS == 0 {
                let length = (done.length as usize).min(RX_ROOM as usize);
                let data = unsafe { core::slice::from_raw_parts(virt(self.rx_buffers[index]), length) };
                frames.push(data.to_vec());
            }
            self.offer(index);
            fence(Ordering::SeqCst);
            self.registers.write(RX_RING + RING_TAIL, index as u32);
            self.rx.next = (index + 1) % self.rx.count;
        }
        self.reclaim();
        frames
    }
}

/// From the interrupt handler for line `irq`: whether it was the card's.
/// Takes no locks and touches no heap.
pub fn interrupt(irq: u8) -> bool {
    let base = REGISTERS.load(Ordering::Relaxed);
    if base == 0 || IRQ_LINE.load(Ordering::Relaxed) != irq {
        return false;
    }
    Registers(base).read(ICR) != 0
}
