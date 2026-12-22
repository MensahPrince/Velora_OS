// ============================================================
// disk.rs
// The machine's disks, whichever way they're attached: to an old IDE
// controller (src/ata.rs) or by SATA (src/ahci.rs). src/fs.rs only sees
// this.
// ============================================================

use crate::error::Error;
use crate::{ahci, ata, pci};
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

pub const SECTOR_SIZE: usize = 512;

/// The IDE driver's sector numbers have 28 bits.
const IDE_END: u64 = 1 << 28;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drive {
    Ide(ata::Drive),
    /// Counting from 0.
    Sata(usize),
}

/// A disk, and how many sectors of it can be reached.
#[derive(Debug, Clone, Copy)]
pub struct Disk {
    pub drive: Drive,
    pub sectors: u64,
}

static DISKS: Mutex<Vec<Disk>> = Mutex::new(Vec::new());

/// Find the disks: once, at boot.
pub fn init() {
    let mut disks = Vec::new();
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
        }
    }

    /// Linux's number for partition `partition` of it (0 for all of it):
    /// 3 and 0 to 127 for /dev/hda and hdb, 8 and 0 to 255 for /dev/sda on.
    pub fn number(self, partition: u64) -> (u64, u64) {
        match self {
            Drive::Ide(ata::Drive::Primary) => (3, partition),
            Drive::Ide(ata::Drive::Secondary) => (3, 64 + partition),
            Drive::Sata(index) => (8, 16 * index as u64 + partition),
        }
    }

    /// Linux's name for that, in /dev.
    pub fn name(self, partition: u64) -> String {
        let (kind, index) = match self {
            Drive::Ide(ata::Drive::Primary) => ("hd", 0),
            Drive::Ide(ata::Drive::Secondary) => ("hd", 1),
            Drive::Sata(index) => ("sd", index as u8),
        };
        let letter = (b'a' + index) as char;
        if partition == 0 { alloc::format!("{kind}{letter}") } else { alloc::format!("{kind}{letter}{partition}") }
    }
}
