// ============================================================
// disk.rs
// The machine's disks, whichever way they're attached: to an old IDE
// controller (src/ata.rs) or by SATA (src/ahci.rs). src/fs.rs only sees
// this.
//
// Or there's a single one that isn't a disk: memory, which the UEFI loader
// has filled from a USB stick (see stick.md). Then the drivers for real
// disks are never started, so nothing on this machine's own can change.
// The stick it was started from can have the files itself, then: see
// `keep_on_stick` in src/fs.rs.
// ============================================================

use crate::error::Error;
use crate::usb::storage;
use crate::{ahci, ata, behind, pci};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

pub const SECTOR_SIZE: usize = 512;

/// The IDE driver's sector numbers have 28 bits.
const IDE_END: u64 = 1 << 28;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drive {
    Ide(ata::Drive),
    /// Counting from 0.
    Sata(usize),
    Memory,
    /// A stick (src/usb/storage.rs), by its number there. It isn't among
    /// `all`: it can come and go.
    Usb(u32),
}

/// Where `Drive::Memory` is, in the map of physical memory.
static MEMORY: AtomicU64 = AtomicU64::new(0);
static MEMORY_SECTORS: AtomicU64 = AtomicU64::new(0);

/// A disk, and how many sectors of it can be reached.
#[derive(Debug, Clone, Copy)]
pub struct Disk {
    pub drive: Drive,
    pub sectors: u64,
}

static DISKS: Mutex<Vec<Disk>> = Mutex::new(Vec::new());

/// Find the disks: once, at boot. If the files are in memory, at `files`
/// (the physical address, and the size), that's the only one, and nothing
/// is asked of any other.
pub fn init(files: Option<(u64, u64)>) {
    let mut disks = Vec::new();
    if let Some((address, size)) = files {
        match crate::memory::device_memory(address, size) {
            Some(at) => {
                MEMORY.store(at, Ordering::Relaxed);
                MEMORY_SECTORS.store(size / SECTOR_SIZE as u64, Ordering::Relaxed);
                disks.push(Disk { drive: Drive::Memory, sectors: size / SECTOR_SIZE as u64 });
                crate::serial_println!("[disk]  {} MiB of files in memory; this machine's disks are left alone", size >> 20);
            }
            None => {
                crate::serial_println!("[disk]  FAILED: the files are out of reach, at {:#x}", address);
            }
        }
        *DISKS.lock() = disks;
        return;
    }
    for drive in [ata::Drive::Primary, ata::Drive::Secondary] {
        if let Some(sectors) = ata::sectors(drive) {
            disks.push(Disk { drive: Drive::Ide(drive), sectors: (sectors as u64).min(IDE_END) });
        }
    }
    for index in 0..ahci::init(&pci::scan()) {
        if let Some(sectors) = ahci::sectors(index) {
            disks.push(Disk { drive: Drive::Sata(index), sectors });
        }
    }
    *DISKS.lock() = disks;
}

/// Every disk there is, those on IDE first.
pub fn all() -> Vec<Disk> {
    DISKS.lock().clone()
}

impl Drive {
    /// Read from sector `lba` on into `buffers`, one after another, each a
    /// whole number of sectors long. (The IDE driver panics when the disk
    /// reports an error, rather than returning one.)
    pub fn read(self, lba: u64, buffers: &mut [&mut [u8]]) -> Result<(), Error> {
        match self {
            Drive::Ide(drive) => {
                ata::read(drive, lba as u32, buffers);
                Ok(())
            }
            Drive::Sata(index) => ahci::read(index, lba, buffers),
            Drive::Usb(id) => behind::read(id, lba, buffers),
            Drive::Memory => {
                let mut from = in_memory(lba, buffers.iter().map(|buffer| buffer.len()).sum())?;
                for buffer in buffers {
                    unsafe { core::ptr::copy_nonoverlapping(from, buffer.as_mut_ptr(), buffer.len()) };
                    from = unsafe { from.add(buffer.len()) };
                }
                Ok(())
            }
        }
    }

    /// Write `buffers` from sector `lba` on. It may stay in the disk's
    /// write cache until `flush`.
    pub fn write(self, lba: u64, buffers: &[&[u8]]) -> Result<(), Error> {
        match self {
            Drive::Ide(drive) => {
                ata::write(drive, lba as u32, buffers);
                Ok(())
            }
            Drive::Sata(index) => ahci::write(index, lba, buffers),
            Drive::Usb(id) => behind::write(id, lba, buffers),
            Drive::Memory => {
                let mut to = in_memory(lba, buffers.iter().map(|buffer| buffer.len()).sum())?;
                for buffer in buffers {
                    unsafe { core::ptr::copy_nonoverlapping(buffer.as_ptr(), to, buffer.len()) };
                    to = unsafe { to.add(buffer.len()) };
                }
                Ok(())
            }
        }
    }

    /// Have the disk store for good what's been written.
    pub fn flush(self) -> Result<(), Error> {
        match self {
            Drive::Ide(drive) => {
                ata::flush_cache(drive);
                Ok(())
            }
            Drive::Sata(index) => ahci::flush(index),
            Drive::Usb(id) => behind::flush(id),
            Drive::Memory => Ok(()),
        }
    }

    /// Have what's written from now on only stored after what's been
    /// written so far. That takes no waiting where a thread does the
    /// writing (src/behind.rs).
    pub fn barrier(self) -> Result<(), Error> {
        match self {
            Drive::Usb(id) => behind::barrier(id),
            _ => self.flush(),
        }
    }

    /// Linux's number for partition `partition` of it (0 for all of it):
    /// 3 and 0 to 127 for /dev/hda and hdb, 8 and 0 to 255 for /dev/sda on,
    /// 1 and 0 for /dev/ram0.
    pub fn number(self, partition: u64) -> (u64, u64) {
        match self {
            Drive::Ide(ata::Drive::Primary) => (3, partition),
            Drive::Ide(ata::Drive::Secondary) => (3, 64 + partition),
            Drive::Sata(index) => (8, 16 * index as u64 + partition),
            Drive::Usb(id) => (8, 16 * storage::letter(id) as u64 + partition),
            Drive::Memory => (1, partition),
        }
    }

    /// Linux's name for that, in /dev.
    pub fn name(self, partition: u64) -> String {
        let (kind, index) = match self {
            Drive::Ide(ata::Drive::Primary) => ("hd", 0),
            Drive::Ide(ata::Drive::Secondary) => ("hd", 1),
            Drive::Sata(index) => ("sd", index as u8),
            Drive::Usb(id) => ("sd", storage::letter(id) as u8),
            Drive::Memory => return String::from("ram0"),
        };
        let letter = (b'a' + index) as char;
        if partition == 0 { alloc::format!("{kind}{letter}") } else { alloc::format!("{kind}{letter}{partition}") }
    }
}

/// Where sector `lba` of `Drive::Memory` is, with `bytes` from there on all
/// inside it.
fn in_memory(lba: u64, bytes: usize) -> Result<*mut u8, Error> {
    let sectors = MEMORY_SECTORS.load(Ordering::Relaxed);
    let end = lba.checked_add(bytes.div_ceil(SECTOR_SIZE) as u64).ok_or(Error::DeviceFailed)?;
    if end > sectors {
        return Err(Error::DeviceFailed);
    }
    Ok((MEMORY.load(Ordering::Relaxed) + lba * SECTOR_SIZE as u64) as *mut u8)
}
