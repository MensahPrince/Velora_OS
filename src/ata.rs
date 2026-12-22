// ============================================================
// ata.rs
// A minimal ATA PIO (Programmed I/O) driver: enough to read and write
// sectors on either drive on the primary IDE bus, by polling. No
// interrupts, no DMA — the standard legacy ATA I/O ports
// (0x1F0-0x1F7) work unchanged from 1990s hardware through today's
// chipsets running in IDE-compatibility mode, and QEMU emulates them for
// its `-drive` disks without any extra configuration. The master drive is
// the very same one this kernel itself boots from, which is what makes
// this driver's own first real test — reading sector 0 back and checking
// for the boot signature BIOS itself required to be there — a check
// against a real, independently-verifiable disk rather than something
// this driver invented for itself to pass. The slave drive carries no
// boot code at all; it exists purely to hold the filesystem
// `src/fs.rs` keeps there (see `Drive::Secondary`).
// ============================================================

use x86_64::instructions::port::Port;

const DATA: u16 = 0x1F0;
const SECTOR_COUNT: u16 = 0x1F2;
const LBA_LOW: u16 = 0x1F3;
const LBA_MID: u16 = 0x1F4;
const LBA_HIGH: u16 = 0x1F5;
const DRIVE_HEAD: u16 = 0x1F6;
const COMMAND_STATUS: u16 = 0x1F7;

const CMD_READ_SECTORS: u8 = 0x20;
const CMD_WRITE_SECTORS: u8 = 0x30;
const CMD_CACHE_FLUSH: u8 = 0xE7;
const CMD_IDENTIFY: u8 = 0xEC;

const STATUS_ERR: u8 = 1 << 0;
const STATUS_DRQ: u8 = 1 << 3;
const STATUS_BSY: u8 = 1 << 7;

/// How many times to poll the status register before giving up on a drive
/// that never becomes ready. Not a real timeout (this driver has no clock
/// to measure against) — just an upper bound on how long a broken wait can
/// spin before turning into a clear panic instead of hanging forever.
///
/// The original value here (100_000) turned out to be a lot more marginal
/// than it looked: it broke when unrelated scheduler changes elsewhere in
/// the kernel shifted the compiled binary's timing enough to tip a
/// previously-comfortable margin into an occasional failure — without
/// changing anything about the ATA driver itself or the order it runs in.
/// A hardcoded iteration count is fundamentally a proxy for wall-clock
/// time, not a real one, and 100_000 iterations apparently wasn't enough
/// slack against that kind of incidental drift. This is generously larger
/// specifically so it stops being sensitive to that: even at this size, a
/// modern CPU (or QEMU's emulation of one) burns through it in a small
/// fraction of a second, so a genuinely broken drive still fails fast.
const POLL_ATTEMPTS: u32 = 10_000_000;

pub const SECTOR_SIZE: usize = 512;

/// Which of the two drives on the primary IDE bus to address. Both share
/// the same I/O ports (0x1F0-0x1F7) — only the drive-select bit written to
/// `DRIVE_HEAD` differs — so supporting a second disk doesn't need a
/// second bus's worth of ports, just this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drive {
    /// The disk this kernel itself boots from (QEMU's first `-drive`).
    Primary,
    /// A second disk attached purely for data: the filesystem, unless
    /// it's in a partition of the first (see `fs::find`).
    Secondary,
}

impl Drive {
    /// The drive-select nibble `read_sector` ORs into `DRIVE_HEAD`: bit 4
    /// clear selects the master drive, set selects the slave — the rest of
    /// the byte (bits 5,6,7 and the top LBA bits) is filled in by the
    /// caller.
    fn select_bit(self) -> u8 {
        match self {
            Drive::Primary => 0x00,
            Drive::Secondary => 0x10,
        }
    }
}

/// How many sectors `drive` has, or `None` if there's no such disk (ATA
/// IDENTIFY DEVICE). A CD drive isn't one: it answers with an error.
pub fn sectors(drive: Drive) -> Option<u32> {
    let mut status = Port::<u8>::new(COMMAND_STATUS);
    unsafe {
        Port::<u8>::new(DRIVE_HEAD).write(0xE0 | drive.select_bit());
        // The drive has 400 ns to answer to being selected; each read of
        // the port takes about 100. With no drive there, nothing drives
        // the bus (all ones), or the other one answers for it with 0.
        for _ in 0..15 {
            status.read();
        }
        if matches!(status.read(), 0 | 0xFF) {
            return None;
        }
        wait_until_not_busy();
        Port::<u8>::new(COMMAND_STATUS).write(CMD_IDENTIFY);
        for _ in 0..POLL_ATTEMPTS {
            let now = status.read();
            if now == 0 || now & STATUS_BSY == 0 && now & STATUS_ERR != 0 {
                return None;
            }
            if now & STATUS_BSY == 0 && now & STATUS_DRQ != 0 {
                let mut data = Port::<u16>::new(DATA);
                let words: [u16; 256] = core::array::from_fn(|_| data.read());
                // Words 60 and 61: what 28-bit addresses reach.
                return Some(words[60] as u32 | (words[61] as u32) << 16);
            }
        }
        None
    }
}

/// Read one 512-byte sector at LBA `lba` from `drive` into `buf`.
///
/// # Panics
/// As `read`.
pub fn read_sector(drive: Drive, lba: u32, buf: &mut [u8; SECTOR_SIZE]) {
    read(drive, lba, &mut [buf]);
}

/// The most sectors one command moves.
const MAX_SECTORS: usize = 256;

/// Read from sector `lba` of `drive` on into `buffers`, one after another.
/// Each is a whole number of sectors long. One command asks for up to 256
/// sectors, which is much faster than one each.
///
/// # Panics
/// If the drive reports an error, or never becomes ready. This is a
/// synchronous, polling-only driver with no way to report an I/O error
/// back to a caller yet — the same "fail loudly with a clear message"
/// choice this kernel already makes elsewhere for infrastructure that
/// isn't expected to fail under normal conditions (e.g. the frame
/// allocator running out of memory). A real block-device abstraction that
/// returns `Result` is natural follow-up work once something actually
/// needs to recover from a bad read instead of just reporting one.
pub fn read(drive: Drive, lba: u32, buffers: &mut [&mut [u8]]) {
    let count: usize = buffers.iter().map(|buffer| buffer.len() / SECTOR_SIZE).sum();
    let sectors = buffers.iter_mut().flat_map(|buffer| buffer.chunks_exact_mut(SECTOR_SIZE));
    for (done, sector) in sectors.enumerate() {
        unsafe {
            if done % MAX_SECTORS == 0 {
                wait_until_not_busy();
                select_and_address(drive, lba + done as u32, (count - done).min(MAX_SECTORS));
                Port::<u8>::new(COMMAND_STATUS).write(CMD_READ_SECTORS);
            }
            // The drive says when each sector is ready.
            wait_for_data();
            // The data port is 16 bits wide; a 512-byte sector is 256 words.
            // `rep insw` reads them all straight into the buffer in one
            // instruction, which an emulator handles far faster than 256
            // separate reads. The words arrive little-endian, the order the
            // bytes sit on disk.
            core::arch::asm!(
                "rep insw",
                in("dx") DATA,
                inout("rdi") sector.as_mut_ptr() => _,
                inout("rcx") SECTOR_SIZE / 2 => _,
                options(nostack, preserves_flags),
            );
        }
    }
}

/// Write `buffers`, one after another, from sector `lba` of `drive` on:
/// `read` the other way.
///
/// The drive may hold the data in its own write cache after this returns;
/// call `flush_cache` to be sure it has reached the disk.
///
/// # Panics
/// Same conditions as `read`.
pub fn write(drive: Drive, lba: u32, buffers: &[&[u8]]) {
    let count: usize = buffers.iter().map(|buffer| buffer.len() / SECTOR_SIZE).sum();
    let sectors = buffers.iter().flat_map(|buffer| buffer.chunks_exact(SECTOR_SIZE));
    for (done, sector) in sectors.enumerate() {
        unsafe {
            if done % MAX_SECTORS == 0 {
                wait_until_not_busy();
                select_and_address(drive, lba + done as u32, (count - done).min(MAX_SECTORS));
                Port::<u8>::new(COMMAND_STATUS).write(CMD_WRITE_SECTORS);
            }
            // The drive raises DRQ when it's ready to accept a sector.
            wait_for_data();
            // All 256 words in one `rep outsw`, as `read` does.
            core::arch::asm!(
                "rep outsw",
                in("dx") DATA,
                inout("rsi") sector.as_ptr() => _,
                inout("rcx") SECTOR_SIZE / 2 => _,
                options(nostack, preserves_flags, readonly),
            );
            if (done + 1) % MAX_SECTORS == 0 || done + 1 == count {
                wait_until_not_busy();
                check_error();
            }
        }
    }
}

/// Ask `drive` to write everything in its write cache out to the disk
/// (ATA FLUSH CACHE), and wait until it has.
pub fn flush_cache(drive: Drive) {
    unsafe {
        wait_until_not_busy();
        Port::<u8>::new(DRIVE_HEAD).write(0xE0 | drive.select_bit());
        Port::<u8>::new(COMMAND_STATUS).write(CMD_CACHE_FLUSH);
        wait_until_not_busy();
        check_error();
    }
}

/// Select `drive` and load `lba` and a count of `sectors` (up to 256) into
/// the task-file registers, ready for a read or write command.
///
/// # Safety
/// Same requirement as `wait_until_not_busy`.
unsafe fn select_and_address(drive: Drive, lba: u32, sectors: usize) {
    assert!(lba < (1 << 28), "LBA28 only supports 28-bit sector addresses");
    unsafe {
        // 0xE0: LBA mode, plus the drive-select bit, plus the top 4 bits of
        // the LBA (bits 24-27) in the low nibble.
        Port::<u8>::new(DRIVE_HEAD).write(0xE0 | drive.select_bit() | ((lba >> 24) & 0x0F) as u8);
        Port::<u8>::new(SECTOR_COUNT).write(sectors as u8); // 0 means 256
        Port::<u8>::new(LBA_LOW).write((lba & 0xFF) as u8);
        Port::<u8>::new(LBA_MID).write(((lba >> 8) & 0xFF) as u8);
        Port::<u8>::new(LBA_HIGH).write(((lba >> 16) & 0xFF) as u8);
    }
}

/// # Safety
/// Same requirement as `wait_until_not_busy`.
unsafe fn check_error() {
    let status = unsafe { Port::<u8>::new(COMMAND_STATUS).read() };
    if status & STATUS_ERR != 0 {
        panic!("ATA: drive reported an error (status {:#x})", status);
    }
}

/// # Safety
/// Must only be called with exclusive access to the ATA I/O ports for the
/// duration — true today since this whole driver is synchronous and
/// nothing else touches these ports.
unsafe fn wait_until_not_busy() {
    let mut status_port = Port::<u8>::new(COMMAND_STATUS);
    for _ in 0..POLL_ATTEMPTS {
        if unsafe { status_port.read() } & STATUS_BSY == 0 {
            return;
        }
    }
    panic!("ATA: drive stayed busy for too long");
}

/// # Safety
/// Same requirement as `wait_until_not_busy`.
unsafe fn wait_for_data() {
    let mut status_port = Port::<u8>::new(COMMAND_STATUS);
    for _ in 0..POLL_ATTEMPTS {
        let status = unsafe { status_port.read() };
        if status & STATUS_ERR != 0 {
            panic!("ATA: drive reported an error (status {:#x})", status);
        }
        if status & STATUS_BSY == 0 && status & STATUS_DRQ != 0 {
            return;
        }
    }
    panic!("ATA: drive never became ready to transfer data");
}
