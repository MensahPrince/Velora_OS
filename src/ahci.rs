// ============================================================
// ahci.rs
// SATA disks, on a controller with the standard AHCI interface: what PCs
// have had since about 2006, and what virtual machines offer by default.
// Written from Intel's "Serial ATA AHCI 1.3.1 Specification"; register
// names are the ones there.
//
// The controller's registers are memory (BAR 5): a few for all of it, then
// a set for each port, which has one disk or none. A command is a structure
// in memory (the "command table") with the ATA command and a list of where
// the data goes. The driver points the port's first command header at it
// and sets the first bit of the port's CI register; the controller moves
// the data by DMA, clears the bit, and interrupts.
//
// One command at a time on each disk, through a buffer of its own that's in
// one piece in physical memory. So the caller's memory can be anywhere, and
// the copy costs little next to the disk.
//
// The thread that wants the data sleeps meanwhile. The interrupt handler
// only turns the port's interrupts off and wakes it: what happened is left
// in the port's registers for the thread to see. Should interrupts not
// arrive, it notices, and looks for itself from then on.
//
// A failed command is tried again, after setting the port going again;
// when that doesn't help, the caller gets DeviceFailed.
// ============================================================

use crate::error::Error;
use crate::disk::SECTOR_SIZE;
use crate::memory;
use crate::pci;
use crate::scheduler::{self, Channel, Wait};
use crate::time::uptime_nanos;
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use spin::{Mutex, MutexGuard};

// The controller's registers, offsets into BAR 5.
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0C;
const CAP2: u64 = 0x24;
const BOHC: u64 = 0x28;
/// Where the ports' registers start, and how far apart they are.
const PORTS: u64 = 0x100;
const PORT_SIZE: u64 = 0x80;

/// It can use addresses past 4 GiB.
const CAP_S64A: u32 = 1 << 31;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;
/// The firmware can be asked to let go of the controller.
const CAP2_BOH: u32 = 1 << 0;
const BOHC_BIOS_OWNS: u32 = 1 << 0;
const BOHC_OS_OWNS: u32 = 1 << 1;
const BOHC_BIOS_BUSY: u32 = 1 << 4;

// A port's registers.
const CLB: u64 = 0x00;
const FB: u64 = 0x08;
const P_IS: u64 = 0x10;
const P_IE: u64 = 0x14;
const CMD: u64 = 0x18;
const TFD: u64 = 0x20;
const SIG: u64 = 0x24;
const SSTS: u64 = 0x28;
const SCTL: u64 = 0x2C;
const SERR: u64 = 0x30;
const CI: u64 = 0x38;

/// Process commands; spin up; power on; receive what the disk sends.
const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_FRE: u32 = 1 << 4;
/// Still receiving, still processing: after FRE and ST are cleared.
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
/// The low half of TFD is the disk's status register.
const TFD_ERR: u32 = 1 << 0;
const TFD_DRQ: u32 = 1 << 3;
const TFD_BSY: u32 = 1 << 7;
/// What stops a command: the disk reports an error, or the controller has
/// trouble with memory or the cable.
const IS_ERRORS: u32 = 1 << 30 | 1 << 29 | 1 << 28 | 1 << 27 | 1 << 24;
/// Those, a connection that changes (1 << 22), and the three ways a command
/// can end well.
const INTERRUPTS: u32 = IS_ERRORS | 1 << 22 | 1 << 0 | 1 << 1 | 1 << 5;

const SIGNATURE_DISK: u32 = 0x0000_0101;

const IDENTIFY: u8 = 0xEC;
const READ_DMA_EXT: u8 = 0x25;
const WRITE_DMA_EXT: u8 = 0x35;
const FLUSH_CACHE_EXT: u8 = 0xEA;

// Where things are in a port's page of memory: the command headers (1 KiB),
// what the disk sends (256 bytes), and the one command table.
const HEADERS: u64 = 0;
const RECEIVED: u64 = 1024;
const TABLE: u64 = 2048;
/// Where the list of data's places is in the command table.
const TABLE_DATA: u64 = 0x80;

/// The data buffer, in pages, and so the most one command moves.
const BUFFER_PAGES: u64 = 64;
const BUFFER_SIZE: usize = BUFFER_PAGES as usize * 4096;

const MILLISECOND: u64 = 1_000_000;
/// How long a command may take: a disk that has stopped turning needs some
/// seconds, and one mending a bad sector many. The same as Linux's.
const COMMAND_NANOS: u64 = 30_000 * MILLISECOND;
/// How often a sleeping thread looks for itself.
const LOOK_NANOS: u64 = 10 * MILLISECOND;
/// How often a command is tried.
const TRIES: usize = 3;
/// How many commands may end without their interrupt before giving up on
/// interrupts.
const MISSES: usize = 3;

/// How many controllers there can be.
const MAX_CONTROLLERS: usize = 4;
/// Their registers and interrupt lines, for the interrupt handler: 0 where
/// there's none.
static CONTROLLERS: [AtomicU64; MAX_CONTROLLERS] = [const { AtomicU64::new(0) }; MAX_CONTROLLERS];
static LINES: [AtomicU8; MAX_CONTROLLERS] = [const { AtomicU8::new(0xFF) }; MAX_CONTROLLERS];
/// How many interrupts have come from them.
static INTERRUPT_COUNT: AtomicUsize = AtomicUsize::new(0);
const CHANNEL: Channel = 0xD15C << 48;

static DISKS: Mutex<Vec<Disk>> = Mutex::new(Vec::new());

fn virt(phys: u64) -> *mut u8 {
    (memory::physical_memory_offset().as_u64() + phys) as *mut u8
}

/// Registers, by where they start: a controller's or a port's.
#[derive(Clone, Copy)]
struct Registers(u64);

impl Registers {
    fn read(self, at: u64) -> u32 {
        unsafe { core::ptr::read_volatile((self.0 + at) as *const u32) }
    }
    fn write(self, at: u64, value: u32) {
        unsafe { core::ptr::write_volatile((self.0 + at) as *mut u32, value) }
    }
    fn set(self, at: u64, bits: u32) {
        self.write(at, self.read(at) | bits);
    }
    fn clear(self, at: u64, bits: u32) {
        self.write(at, self.read(at) & !bits);
    }
    fn write_address(self, at: u64, address: u64) {
        self.write(at, address as u32);
        self.write(at + 4, (address >> 32) as u32);
    }
    /// Wait until `bits` are all clear, at most `milliseconds`.
    fn cleared(self, at: u64, bits: u32, milliseconds: u64) -> bool {
        wait_for(milliseconds, || self.read(at) & bits == 0)
    }
}

fn wait_for(milliseconds: u64, mut done: impl FnMut() -> bool) -> bool {
    let until = uptime_nanos() + milliseconds * MILLISECOND;
    loop {
        if done() {
            return true;
        }
        if uptime_nanos() >= until {
            return done();
        }
        core::hint::spin_loop();
    }
}

/// Why a command didn't work.
#[derive(Clone, Copy)]
enum Trouble {
    /// The disk or controller said so: the port's interrupt status, and the
    /// disk's status and error registers (TFD).
    Failed(u32, u32),
    TimedOut,
    Gone,
}

impl core::fmt::Display for Trouble {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            Trouble::Failed(status, disk) => write!(f, "failed (IS {status:#010x}, TFD {disk:#06x})"),
            Trouble::TimedOut => write!(f, "no answer"),
            Trouble::Gone => write!(f, "the disk is gone"),
        }
    }
}

/// Which way a command moves its data.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    In,
    Out,
}

struct Disk {
    controller: Registers,
    port: Registers,
    /// The port's number.
    number: u32,
    /// The page with the command structures, and the data buffer: physical
    /// addresses.
    page: u64,
    buffer: u64,
    sectors: u64,
    /// Commands whose interrupt never came, in a row.
    misses: usize,
}

impl Disk {
    /// Stop the port, and give it our memory. False if it won't stop.
    fn take_over(&self) -> bool {
        self.port.write(P_IE, 0);
        if !self.stop() {
            return false;
        }
        self.port.clear(CMD, CMD_FRE);
        if !self.port.cleared(CMD, CMD_FR, 500) {
            return false;
        }
        self.port.write_address(CLB, self.page + HEADERS);
        self.port.write_address(FB, self.page + RECEIVED);
        self.port.write(SERR, !0);
        self.port.write(P_IS, !0);
        // The link comes up by itself once these are on, if it isn't.
        self.port.set(CMD, CMD_FRE | CMD_SUD | CMD_POD);
        true
    }

    /// The disk is there, and the link to it is up.
    fn connected(&self) -> bool {
        self.port.read(SSTS) & 0xF == 3
    }

    /// Stop processing commands.
    fn stop(&self) -> bool {
        self.port.clear(CMD, CMD_ST);
        self.port.cleared(CMD, CMD_CR, 500)
    }

    /// Reset the link, and the disk with it.
    fn reset(&self) {
        let control = self.port.read(SCTL) & !0xF;
        self.port.write(SCTL, control | 1);
        wait_for(2, || false); // 1 ms at least
        self.port.write(SCTL, control);
        wait_for(1000, || self.connected());
        self.port.write(SERR, !0);
    }

    /// Start processing commands, once the disk is ready for them.
    fn start(&self) -> bool {
        if !self.port.cleared(TFD, TFD_BSY | TFD_DRQ, 1000) {
            self.reset();
            // One that has to start turning takes a while.
            if !self.connected() || !self.port.cleared(TFD, TFD_BSY | TFD_DRQ, 10_000) {
                return false;
            }
        }
        self.port.write(P_IS, !0);
        self.port.set(CMD, CMD_ST);
        true
    }

    /// Do one command, on `count` sectors from `lba` on, with `bytes` of
    /// the buffer.
    fn command(&mut self, command: u8, lba: u64, count: usize, bytes: usize, way: Way) -> Result<(), Error> {
        for attempt in 1..=TRIES {
            let trouble = match self.attempt(command, lba, count, bytes, way) {
                Ok(()) => return Ok(()),
                Err(trouble) => trouble,
            };
            crate::serial_println!(
                "[ahci]  port {}: command {:#04x}, sector {}, attempt {}: {}",
                self.number, command, lba, attempt, trouble
            );
            // Set the port going again: the error stopped it.
            let stopped = self.stop();
            self.port.write(SERR, !0);
            if !stopped || matches!(trouble, Trouble::TimedOut) {
                self.reset();
            }
            if !self.connected() || !self.start() {
                return Err(Error::DeviceFailed);
            }
        }
        Err(Error::DeviceFailed)
    }

    fn attempt(&mut self, command: u8, lba: u64, count: usize, bytes: usize, way: Way) -> Result<(), Trouble> {
        if !self.connected() {
            return Err(Trouble::Gone);
        }
        // The command, as the bytes sent to the disk ("register FIS, host to
        // device"), with 48-bit sector numbers.
        let [a, b, c, d, e, f, ..] = lba.to_le_bytes();
        let [low, high, ..] = count.to_le_bytes();
        let fis = [0x27u8, 0x80, command, 0, a, b, c, 0x40, d, e, f, 0, low, high, 0, 0, 0, 0, 0, 0];
        let places = if bytes == 0 { 0 } else { 1 };
        unsafe {
            let table = virt(self.page + TABLE);
            core::ptr::copy_nonoverlapping(fis.as_ptr(), table, fis.len());
            // The data: where, and its length less one.
            let data = table.add(TABLE_DATA as usize) as *mut u32;
            data.write_volatile(self.buffer as u32);
            data.add(1).write_volatile((self.buffer >> 32) as u32);
            data.add(2).write_volatile(0);
            data.add(3).write_volatile((bytes as u32).saturating_sub(1));
            // The header: the command's length in words, the way, and how
            // many places there are; then where the table is.
            let header = virt(self.page + HEADERS) as *mut u32;
            let write = if way == Way::Out { 1 << 6 } else { 0 };
            header.write_volatile(fis.len() as u32 / 4 | write | places << 16);
            header.add(1).write_volatile(0);
            header.add(2).write_volatile((self.page + TABLE) as u32);
            header.add(3).write_volatile(((self.page + TABLE) >> 32) as u32);
        }
        fence(Ordering::SeqCst);

        let interrupts = INTERRUPT_COUNT.load(Ordering::SeqCst);
        self.port.write(P_IS, !0);
        self.controller.write(IS, 1 << self.number);
        self.port.write(P_IE, INTERRUPTS);
        self.port.write(CI, 1);
        let (result, slept) = self.wait();
        self.port.write(P_IE, 0);
        fence(Ordering::SeqCst);

        if INTERRUPT_COUNT.load(Ordering::SeqCst) != interrupts {
            self.misses = 0;
        } else if slept && self.misses < MISSES {
            self.misses += 1;
            if self.misses == MISSES {
                crate::serial_println!("[ahci]  port {}: no interrupts, so watching it instead", self.number);
            }
        }
        result
    }

    /// Wait for the command to end. Also returns whether the thread slept.
    fn wait(&self) -> (Result<(), Trouble>, bool) {
        let give_up = uptime_nanos() + COMMAND_NANOS;
        // (The boot thread doesn't sleep: it goes round and round.)
        let can_sleep = x86_64::instructions::interrupts::are_enabled() && scheduler::may_sleep();
        let mut slept = false;
        loop {
            // Armed before looking, so an interrupt in between isn't lost.
            let look = Wait::new(&[CHANNEL], Some(uptime_nanos() + LOOK_NANOS));
            if let Some(result) = self.finished() {
                return (result, slept);
            }
            if uptime_nanos() >= give_up {
                return (Err(Trouble::TimedOut), slept);
            }
            if !can_sleep {
                core::hint::spin_loop();
            } else if self.misses < MISSES {
                look.sleep();
                slept = true;
            } else {
                scheduler::yield_now();
            }
        }
    }

    /// How the command ended, if it has.
    fn finished(&self) -> Option<Result<(), Trouble>> {
        // This before the interrupt status: an error leaves it as it was.
        let running = self.port.read(CI) & 1 != 0;
        let status = self.port.read(P_IS);
        let disk = self.port.read(TFD);
        if status & IS_ERRORS != 0 || (!running && disk & TFD_ERR != 0) {
            return Some(Err(Trouble::Failed(status, disk)));
        }
        if !running {
            return Some(Ok(()));
        }
        (!self.connected()).then_some(Err(Trouble::Gone))
    }

    /// Ask the disk about itself: how many sectors it has. `None`, and why
    /// on the serial port, if it can't be used.
    fn identify(&mut self) -> Option<u64> {
        self.command(IDENTIFY, 0, 0, SECTOR_SIZE, Way::In).ok()?;
        let words: [u16; 256] =
            core::array::from_fn(|i| unsafe { (virt(self.buffer) as *const u16).add(i).read_volatile() });
        // Word 83, bit 10: 48-bit sector numbers, as every SATA disk of the
        // last twenty years has. Bits 14 and 15 are 01 if the word counts.
        if words[83] & 0xC400 != 0x4400 {
            crate::serial_println!("[ahci]  port {}: a disk without 48-bit addresses, not used", self.number);
            return None;
        }
        // Word 106, bit 12: sectors that aren't 512 bytes.
        if words[106] & 0xD000 == 0x5000 {
            crate::serial_println!("[ahci]  port {}: a disk with large sectors, not used", self.number);
            return None;
        }
        let sectors = (0..4).fold(0u64, |sum, i| sum | (words[100 + i] as u64) << (16 * i));
        // Its name, two letters to a word, the first one high.
        let mut name = [0u8; 40];
        for (pair, word) in name.chunks_exact_mut(2).zip(&words[27..47]) {
            pair.copy_from_slice(&word.to_be_bytes());
        }
        let name = core::str::from_utf8(&name).unwrap_or("?").trim();
        crate::serial_println!("[ahci]  port {}: {}, {} MiB", self.number, name, sectors / 2048);
        Some(sectors)
    }
}

/// Start every AHCI controller, and find the disks on them. Returns how many
/// there are. Once, at boot, with interrupts on.
pub fn init(devices: &[pci::Device]) -> usize {
    let mut disks = Vec::new();
    // Mass storage, SATA, with the AHCI interface.
    let controllers = devices.iter().filter(|d| d.class == 1 && d.subclass == 6 && d.interface == 1);
    for (index, device) in controllers.take(MAX_CONTROLLERS).enumerate() {
        start_controller(index, device, &mut disks);
    }
    let count = disks.len();
    *lock() = disks;
    count
}

fn start_controller(index: usize, device: &pci::Device, disks: &mut Vec<Disk>) {
    let Some(phys) = device.memory_bar(5) else { return };
    let Some(base) = memory::map_registers(phys, PORTS + 32 * PORT_SIZE) else {
        crate::serial_println!("[ahci]  the controller's registers at {:#x} can't be reached", phys);
        return;
    };
    device.enable(pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER);
    let controller = Registers(base);
    controller.set(GHC, GHC_AE);
    if controller.read(CAP2) & CAP2_BOH != 0 {
        controller.set(BOHC, BOHC_OS_OWNS);
        // It has 25 ms to say it's busy, and then 2 s to finish.
        wait_for(25, || controller.read(BOHC) & (BOHC_BIOS_OWNS | BOHC_BIOS_BUSY) != BOHC_BIOS_OWNS);
        controller.cleared(BOHC, BOHC_BIOS_OWNS | BOHC_BIOS_BUSY, 2000);
    }
    controller.clear(GHC, GHC_IE);

    // The controller as a whole isn't reset: that would also undo what the
    // firmware set up in it (which ports there are, for one). Each port is
    // stopped and started over instead.
    let reach = if controller.read(CAP) & CAP_S64A != 0 { u64::MAX } else { 1 << 32 };
    let ports = controller.read(PI);
    let mut found: Vec<Disk> = Vec::new();
    for number in (0..32).filter(|n| ports & 1 << n != 0) {
        let port = Registers(base + PORTS + number as u64 * PORT_SIZE);
        // An empty port needs no memory, unless the disk hasn't been woken.
        if port.read(CMD) & CMD_SUD != 0 && port.read(SSTS) & 0xF == 0 {
            port.write(P_IE, 0);
            continue;
        }
        let frames = memory::allocate_contiguous(1).zip(memory::allocate_contiguous(BUFFER_PAGES));
        let Some((page, buffer)) = frames else {
            crate::serial_println!("[ahci]  no memory for port {}", number);
            break;
        };
        let (page, buffer) = (page.start_address().as_u64(), buffer.start_address().as_u64());
        if page.max(buffer) + BUFFER_SIZE as u64 > reach {
            crate::serial_println!("[ahci]  port {}: its memory is out of the controller's reach", number);
            break;
        }
        unsafe { core::ptr::write_bytes(virt(page), 0, 4096) };
        let disk = Disk { controller, port, number, page, buffer, sectors: 0, misses: 0 };
        if disk.take_over() {
            found.push(disk);
        } else {
            crate::serial_println!("[ahci]  port {} doesn't stop, not used", number);
        }
    }
    // All of them together, so empty ports don't each take this long.
    wait_for(1000, || found.iter().all(|disk| disk.connected()));

    CONTROLLERS[index].store(base, Ordering::SeqCst);
    LINES[index].store(device.irq_line, Ordering::SeqCst);
    controller.write(IS, !0);
    controller.set(GHC, GHC_IE);
    crate::interrupts::unmask_irq(device.irq_line);

    let before = disks.len();
    for mut disk in found {
        if !disk.connected() {
            continue;
        }
        if !disk.start() {
            crate::serial_println!("[ahci]  port {}: the disk isn't getting ready, not used", disk.number);
            continue;
        }
        // CD drives and port multipliers have others.
        let signature = disk.port.read(SIG);
        if signature != SIGNATURE_DISK {
            crate::serial_println!("[ahci]  port {}: not a disk ({:#010x})", disk.number, signature);
            disk.stop();
            continue;
        }
        if let Some(sectors) = disk.identify() {
            disk.sectors = sectors;
            disks.push(disk);
        }
    }
    crate::serial_println!(
        "[ahci]  controller {:04x}:{:04x}, IRQ {}, {} disk{}",
        device.vendor, device.device, device.irq_line,
        disks.len() - before, if disks.len() - before == 1 { "" } else { "s" }
    );
}

/// The disks, locked. Whoever has them may be asleep, waiting for one.
fn lock() -> MutexGuard<'static, Vec<Disk>> {
    loop {
        if let Some(guard) = DISKS.try_lock() {
            return guard;
        }
        scheduler::yield_now();
    }
}

/// How many sectors disk `index` has.
pub fn sectors(index: usize) -> Option<u64> {
    lock().get(index).map(|disk| disk.sectors)
}

/// Read from sector `lba` of disk `index` on into `buffers`, one after
/// another, each a whole number of sectors long.
pub fn read(index: usize, lba: u64, buffers: &mut [&mut [u8]]) -> Result<(), Error> {
    let mut disks = lock();
    let disk = disks.get_mut(index).ok_or(Error::DeviceFailed)?;
    let total: usize = buffers.iter().map(|buffer| buffer.len()).sum();
    disk.check(lba, total)?;
    // Where the buffer is up to, and how much of it is data.
    let (mut at, mut filled, mut asked) = (0, 0, 0);
    for buffer in buffers.iter_mut() {
        let mut rest = &mut buffer[..];
        while !rest.is_empty() {
            if at == filled {
                filled = (total - asked).min(BUFFER_SIZE);
                let first = lba + (asked / SECTOR_SIZE) as u64;
                disk.command(READ_DMA_EXT, first, filled / SECTOR_SIZE, filled, Way::In)?;
                asked += filled;
                at = 0;
            }
            let count = rest.len().min(filled - at);
            let (now, later) = rest.split_at_mut(count);
            unsafe { core::ptr::copy_nonoverlapping(virt(disk.buffer).add(at), now.as_mut_ptr(), count) };
            at += count;
            rest = later;
        }
    }
    Ok(())
}

/// Write `buffers`, one after another, from sector `lba` of disk `index` on.
/// The disk may keep it in its write cache until `flush`.
pub fn write(index: usize, lba: u64, buffers: &[&[u8]]) -> Result<(), Error> {
    let mut disks = lock();
    let disk = disks.get_mut(index).ok_or(Error::DeviceFailed)?;
    let total: usize = buffers.iter().map(|buffer| buffer.len()).sum();
    disk.check(lba, total)?;
    let (mut at, mut sent) = (0, 0);
    for buffer in buffers {
        let mut rest = *buffer;
        while !rest.is_empty() {
            let (now, later) = rest.split_at(rest.len().min(BUFFER_SIZE - at));
            unsafe { core::ptr::copy_nonoverlapping(now.as_ptr(), virt(disk.buffer).add(at), now.len()) };
            at += now.len();
            rest = later;
            if at == BUFFER_SIZE || sent + at == total {
                let first = lba + (sent / SECTOR_SIZE) as u64;
                disk.command(WRITE_DMA_EXT, first, at / SECTOR_SIZE, at, Way::Out)?;
                sent += at;
                at = 0;
            }
        }
    }
    Ok(())
}

/// Have disk `index` put its write cache on the disk, and wait until it has.
pub fn flush(index: usize) -> Result<(), Error> {
    lock().get_mut(index).ok_or(Error::DeviceFailed)?.command(FLUSH_CACHE_EXT, 0, 0, 0, Way::In)
}

impl Disk {
    /// DeviceFailed unless `bytes` are whole sectors, all of them on the disk.
    fn check(&self, lba: u64, bytes: usize) -> Result<(), Error> {
        let end = lba.checked_add((bytes / SECTOR_SIZE) as u64).ok_or(Error::DeviceFailed)?;
        if bytes % SECTOR_SIZE == 0 && end <= self.sectors { Ok(()) } else { Err(Error::DeviceFailed) }
    }
}

/// From the interrupt handler for line `irq`: wake whoever waits for the
/// disk, if it was one's. Takes no locks but the scheduler's, and leaves
/// what happened in the port's registers.
pub fn interrupt(irq: u8) {
    for (base, line) in CONTROLLERS.iter().zip(&LINES) {
        let base = base.load(Ordering::Relaxed);
        if base == 0 || line.load(Ordering::Relaxed) != irq {
            continue;
        }
        let controller = Registers(base);
        let ports = controller.read(IS);
        if ports == 0 {
            continue;
        }
        for number in (0..32).filter(|n| ports & 1 << n != 0) {
            Registers(base + PORTS + number * PORT_SIZE).write(P_IE, 0);
        }
        controller.write(IS, ports);
        INTERRUPT_COUNT.fetch_add(1, Ordering::SeqCst);
        scheduler::wake(CHANNEL);
    }
}
