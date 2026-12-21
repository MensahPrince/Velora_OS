// ============================================================
// net/virtio_net.rs
// The network card QEMU gives Velora: virtio-net, through virtio's legacy
// PCI interface (registers in an I/O port BAR), as Linux's
// drivers/virtio/virtio_pci_legacy.c and drivers/net/virtio_net.c drive
// it. The register layout, ring layout and feature bits are virtio's
// (include/uapi/linux/virtio_pci.h, virtio_ring.h, virtio_net.h).
//
// A virtqueue is three parts in one physically contiguous block the card
// reads and writes by DMA: the descriptor table (each entry a buffer's
// physical address, length and flags, chained by `next`), the available
// ring (buffers the driver offers the card) and, at the next page, the
// used ring (buffers the card is done with, and how much it wrote).
//
// Queue 0 receives and queue 1 sends. Every buffer is one frame of
// memory and owns two descriptors for good: the 10-byte virtio-net
// header (no features that need it are asked for, so it's all zeros),
// then the Ethernet frame. Two descriptors, not one, because a legacy
// device that doesn't offer VIRTIO_F_ANY_LAYOUT wants the header on its
// own.
//
// The card interrupts on its legacy INTx line, through the PIC; the
// handler only reads the interrupt status register (which acknowledges
// it) and wakes the network thread, which does the rest.
// ============================================================

use crate::memory;
use crate::pci;
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicU16, AtomicU8, Ordering};
use x86_64::instructions::port::Port;

const VENDOR_VIRTIO: u16 = 0x1AF4;
/// Transitional (legacy-capable) virtio devices are 0x1000-0x103F; the
/// subsystem id says which kind (1: network card).
const LEGACY_DEVICES: core::ops::RangeInclusive<u16> = 0x1000..=0x103F;
const SUBSYSTEM_NET: u16 = 1;

// Legacy registers, offsets into the I/O BAR.
const HOST_FEATURES: u16 = 0;
const GUEST_FEATURES: u16 = 4;
const QUEUE_PFN: u16 = 8;
const QUEUE_NUM: u16 = 12;
const QUEUE_SEL: u16 = 14;
const QUEUE_NOTIFY: u16 = 16;
const STATUS: u16 = 18;
const ISR: u16 = 19;
/// Device-specific configuration, without MSI-X.
const CONFIG: u16 = 20;

// Device status bits.
const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FAILED: u8 = 0x80;

// Feature bits asked for: the card's MAC address and its link status.
const NET_F_MAC: u32 = 1 << 5;
const NET_F_STATUS: u32 = 1 << 16;
const NET_S_LINK_UP: u16 = 1;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

/// struct virtio_net_hdr, without VIRTIO_NET_F_MRG_RXBUF.
const NET_HDR_LEN: usize = 10;
/// Room for a frame: 1514 bytes, the largest with a 1500-byte MTU.
const FRAME_ROOM: usize = 1536;
/// Send buffers: more than enough for what one network thread writes.
const TX_BUFFERS: usize = 32;

const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;

/// The card's I/O base and interrupt line, for the interrupt handler
/// (which mustn't take locks or touch the heap): 0 and 0xFF when there's
/// no card.
static IO_BASE: AtomicU16 = AtomicU16::new(0);
static IRQ_LINE: AtomicU8 = AtomicU8::new(0xFF);

fn outb(port: u16, value: u8) {
    unsafe { Port::<u8>::new(port).write(value) }
}
fn inb(port: u16) -> u8 {
    unsafe { Port::<u8>::new(port).read() }
}
fn outw(port: u16, value: u16) {
    unsafe { Port::<u16>::new(port).write(value) }
}
fn inw(port: u16) -> u16 {
    unsafe { Port::<u16>::new(port).read() }
}
fn outl(port: u16, value: u32) {
    unsafe { Port::<u32>::new(port).write(value) }
}
fn inl(port: u16) -> u32 {
    unsafe { Port::<u32>::new(port).read() }
}

/// A physical address's place in the kernel's map of all physical memory.
fn virt(phys: u64) -> *mut u8 {
    (memory::physical_memory_offset().as_u64() + phys) as *mut u8
}

/// One virtqueue.
struct Queue {
    size: u16,
    /// Where it starts, in the map of physical memory.
    base: *mut u8,
    used_offset: usize,
    /// The available ring's index as last written (the card only reads
    /// it), and how far into the used ring this driver has read.
    avail_idx: u16,
    last_used: u16,
}

// The queue's memory is only reached through the device's lock.
unsafe impl Send for Queue {}

impl Queue {
    /// Set up queue `index` of the card at `io`: None if the card has no
    /// such queue or there's no memory for it.
    fn new(io: u16, index: u16) -> Option<Queue> {
        outw(io + QUEUE_SEL, index);
        let size = inw(io + QUEUE_NUM);
        if size == 0 || !size.is_power_of_two() {
            return None;
        }
        // vring_size(): descriptors (16 bytes each) and the available
        // ring (flags, idx, ring, used_event), then, page-aligned, the
        // used ring (flags, idx, ring of 8-byte entries, avail_event).
        let n = size as usize;
        let used_offset = (16 * n + 2 * (3 + n) + 4095) & !4095;
        let total = used_offset + 2 * 3 + 8 * n;
        let pages = total.div_ceil(4096) as u64;
        let frame = memory::allocate_contiguous(pages)?;
        let phys = frame.start_address().as_u64();
        let base = virt(phys);
        unsafe { core::ptr::write_bytes(base, 0, pages as usize * 4096) };
        outl(io + QUEUE_PFN, (phys >> 12) as u32);
        Some(Queue { size, base, used_offset, avail_idx: 0, last_used: 0 })
    }

    /// Fill in descriptor `index`.
    fn set_desc(&mut self, index: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let at = unsafe { self.base.add(16 * index as usize) };
        unsafe {
            core::ptr::write_volatile(at as *mut u64, addr);
            core::ptr::write_volatile(at.add(8) as *mut u32, len);
            core::ptr::write_volatile(at.add(12) as *mut u16, flags);
            core::ptr::write_volatile(at.add(14) as *mut u16, next);
        }
    }

    fn set_desc_len(&mut self, index: u16, len: u32) {
        unsafe { core::ptr::write_volatile(self.base.add(16 * index as usize + 8) as *mut u32, len) };
    }

    /// Offer the chain starting at descriptor `head` to the card.
    fn offer(&mut self, head: u16) {
        let ring = 16 * self.size as usize;
        let slot = (self.avail_idx % self.size) as usize;
        unsafe { core::ptr::write_volatile(self.base.add(ring + 4 + 2 * slot) as *mut u16, head) };
        self.avail_idx = self.avail_idx.wrapping_add(1);
        // The ring entry before the index that makes it visible.
        fence(Ordering::SeqCst);
        unsafe { core::ptr::write_volatile(self.base.add(ring + 2) as *mut u16, self.avail_idx) };
        fence(Ordering::SeqCst);
    }

    /// The next chain the card has finished with: (its head, the bytes
    /// it wrote).
    fn take_used(&mut self) -> Option<(u16, u32)> {
        let idx = unsafe { core::ptr::read_volatile(self.base.add(self.used_offset + 2) as *const u16) };
        if idx == self.last_used {
            return None;
        }
        // The index before the entry it covers.
        fence(Ordering::SeqCst);
        let slot = (self.last_used % self.size) as usize;
        let entry = unsafe { self.base.add(self.used_offset + 4 + 8 * slot) };
        let id = unsafe { core::ptr::read_volatile(entry as *const u32) };
        let len = unsafe { core::ptr::read_volatile(entry.add(4) as *const u32) };
        self.last_used = self.last_used.wrapping_add(1);
        Some((id as u16, len))
    }
}

/// The card.
pub struct VirtioNet {
    io: u16,
    rx: Queue,
    tx: Queue,
    /// Receive buffer k (descriptors 2k and 2k+1): its frame's physical
    /// address.
    rx_buffers: Vec<u64>,
    /// Send buffer k likewise, and which send buffers are free.
    tx_buffers: Vec<u64>,
    tx_free: Vec<usize>,
    pub mac: [u8; 6],
    has_status: bool,
}

impl VirtioNet {
    /// Find the card and start it, as `virtio_dev_probe` and
    /// `virtnet_probe` do: reset, acknowledge, agree on features, set up
    /// the queues, fill the receive queue, and say the driver's ready.
    pub fn probe(devices: &[pci::Device]) -> Option<VirtioNet> {
        let device = devices.iter().find(|d| {
            d.vendor == VENDOR_VIRTIO && LEGACY_DEVICES.contains(&d.device) && d.subsystem == SUBSYSTEM_NET
        })?;
        let bar0 = device.bar(0);
        if bar0 & 1 == 0 {
            return None; // not an I/O BAR: no legacy interface
        }
        let io = (bar0 & !3) as u16;
        device.enable(pci::COMMAND_IO | pci::COMMAND_BUS_MASTER);

        outb(io + STATUS, 0); // reset
        outb(io + STATUS, STATUS_ACKNOWLEDGE);
        outb(io + STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        let offered = inl(io + HOST_FEATURES);
        let features = offered & (NET_F_MAC | NET_F_STATUS);
        outl(io + GUEST_FEATURES, features);

        let (Some(rx), Some(tx)) = (Queue::new(io, RX_QUEUE), Queue::new(io, TX_QUEUE)) else {
            outb(io + STATUS, STATUS_FAILED);
            return None;
        };
        let mut mac = [0u8; 6];
        if features & NET_F_MAC != 0 {
            for (i, byte) in mac.iter_mut().enumerate() {
                *byte = inb(io + CONFIG + i as u16);
            }
        } else {
            // A locally administered address of our own.
            mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        }
        let mut card = VirtioNet {
            io,
            rx,
            tx,
            rx_buffers: Vec::new(),
            tx_buffers: Vec::new(),
            tx_free: Vec::new(),
            mac,
            has_status: features & NET_F_STATUS != 0,
        };
        let mut allocator = memory::GlobalFrameAllocator;
        use x86_64::structures::paging::FrameAllocator;
        for k in 0..(card.rx.size / 2) as usize {
            let Some(frame) = allocator.allocate_frame() else { break };
            let phys = frame.start_address().as_u64();
            let (hdr, data) = (2 * k as u16, 2 * k as u16 + 1);
            card.rx.set_desc(hdr, phys, NET_HDR_LEN as u32, DESC_F_WRITE | DESC_F_NEXT, data);
            card.rx.set_desc(data, phys + NET_HDR_LEN as u64, FRAME_ROOM as u32, DESC_F_WRITE, 0);
            card.rx.offer(hdr);
            card.rx_buffers.push(phys);
        }
        for k in 0..TX_BUFFERS.min((card.tx.size / 2) as usize) {
            let Some(frame) = allocator.allocate_frame() else { break };
            let phys = frame.start_address().as_u64();
            unsafe { core::ptr::write_bytes(virt(phys), 0, NET_HDR_LEN) };
            let (hdr, data) = (2 * k as u16, 2 * k as u16 + 1);
            card.tx.set_desc(hdr, phys, NET_HDR_LEN as u32, DESC_F_NEXT, data);
            card.tx.set_desc(data, phys + NET_HDR_LEN as u64, 0, 0, 0);
            card.tx_buffers.push(phys);
            card.tx_free.push(k);
        }
        if card.rx_buffers.is_empty() || card.tx_buffers.is_empty() {
            outb(io + STATUS, STATUS_FAILED);
            return None;
        }
        outb(io + STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_DRIVER_OK);
        outw(io + QUEUE_NOTIFY, RX_QUEUE);
        IO_BASE.store(io, Ordering::SeqCst);
        IRQ_LINE.store(device.irq_line, Ordering::SeqCst);
        Some(card)
    }

    pub fn irq_line(&self) -> u8 {
        IRQ_LINE.load(Ordering::SeqCst)
    }

    /// Whether the link is up (always, if the card can't say).
    pub fn link_up(&self) -> bool {
        !self.has_status || inw(self.io + CONFIG + 6) & NET_S_LINK_UP != 0
    }

    /// Send one Ethernet frame. False if every send buffer is still the
    /// card's, or the frame is too big.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        self.reclaim();
        if frame.len() > FRAME_ROOM {
            return false;
        }
        let Some(k) = self.tx_free.pop() else { return false };
        let phys = self.tx_buffers[k];
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), virt(phys + NET_HDR_LEN as u64), frame.len()) };
        self.tx.set_desc_len(2 * k as u16 + 1, frame.len() as u32);
        self.tx.offer(2 * k as u16);
        outw(self.io + QUEUE_NOTIFY, TX_QUEUE);
        true
    }

    /// Take back the send buffers the card has sent.
    fn reclaim(&mut self) {
        while let Some((head, _)) = self.tx.take_used() {
            let k = head as usize / 2;
            if k < self.tx_buffers.len() && !self.tx_free.contains(&k) {
                self.tx_free.push(k);
            }
        }
    }

    /// Every frame the card has received since last time, copied out;
    /// the buffers go back to the card.
    pub fn receive(&mut self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let mut returned = false;
        while let Some((head, len)) = self.rx.take_used() {
            let k = head as usize / 2;
            let Some(&phys) = self.rx_buffers.get(k) else { continue };
            let len = (len as usize).saturating_sub(NET_HDR_LEN).min(FRAME_ROOM);
            let data = unsafe { core::slice::from_raw_parts(virt(phys + NET_HDR_LEN as u64), len) };
            frames.push(data.to_vec());
            self.rx.offer(head);
            returned = true;
        }
        if returned {
            outw(self.io + QUEUE_NOTIFY, RX_QUEUE);
        }
        self.reclaim();
        frames
    }
}

/// From the interrupt handler for line `irq`: whether it was the card's.
/// Reading the ISR register acknowledges the interrupt (and lowers the
/// line). Takes no locks and touches no heap.
pub fn interrupt(irq: u8) -> bool {
    let io = IO_BASE.load(Ordering::Relaxed);
    if io == 0 || IRQ_LINE.load(Ordering::Relaxed) != irq {
        return false;
    }
    inb(io + ISR) != 0
}
