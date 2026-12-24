// ============================================================
// partitions.rs
// How a disk is divided, from its first sectors: by an MBR's table, or by a
// GPT, which newer systems make. The disk may be anybody's, so nothing in
// it is believed that doesn't fit on it.
// ============================================================

use crate::disk::SECTOR_SIZE;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partition {
    /// As Linux numbers them, from 1: its place in the table.
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
}

/// How many are looked for.
const MOST: usize = 128;
/// In an MBR: there's a GPT.
const GPT: u8 = 0xEE;
/// In an MBR: more partitions are listed inside. (Not read: old disks of
/// PCs have them, sticks hardly ever.)
const EXTENDED: [u8; 3] = [0x05, 0x0F, 0x85];

fn number(bytes: &[u8], at: usize, length: usize) -> u64 {
    bytes[at..at + length].iter().rev().fold(0, |value, byte| value << 8 | *byte as u64)
}

/// The partitions of a disk of `size` sectors, which `read` reads from a
/// sector on. None at all if it isn't divided.
pub fn find<E>(size: u64, mut read: impl FnMut(u64, &mut [u8]) -> Result<(), E>) -> Result<Vec<Partition>, E> {
    let mut first = [0u8; SECTOR_SIZE];
    if size == 0 {
        return Ok(Vec::new());
    }
    read(0, &mut first)?;
    let entries = || first[446..510].chunks_exact(16);
    // A volume on the whole disk begins with code where the table would be.
    let volume = first[54..].starts_with(b"FAT") || first[82..].starts_with(b"FAT") || first[3..].starts_with(b"EXFAT") || first[3..].starts_with(b"NTFS");
    if first[510..] != [0x55, 0xAA] || volume || entries().any(|entry| entry[0] & 0x7F != 0) {
        return Ok(Vec::new());
    }
    if entries().any(|entry| entry[4] == GPT) {
        return gpt(size, read);
    }
    let fits = |p: &Partition| p.start != 0 && p.sectors != 0 && p.start + p.sectors <= size;
    let partition = |(index, entry): (usize, &[u8])| Partition { number: index as u32 + 1, start: number(entry, 8, 4), sectors: number(entry, 12, 4) };
    Ok(entries().enumerate().filter(|(_, entry)| entry[4] != 0 && !EXTENDED.contains(&entry[4])).map(partition).filter(fits).collect())
}

fn gpt<E>(size: u64, mut read: impl FnMut(u64, &mut [u8]) -> Result<(), E>) -> Result<Vec<Partition>, E> {
    let mut found = Vec::new();
    let mut sector = [0u8; SECTOR_SIZE];
    if size < 3 {
        return Ok(found);
    }
    read(1, &mut sector)?;
    let (table, count, length) = (number(&sector, 72, 8), number(&sector, 80, 4) as usize, number(&sector, 84, 4) as usize);
    if !sector.starts_with(b"EFI PART") || !matches!(length, 128 | 256 | 512) || table < 2 {
        return Ok(found);
    }
    let each = SECTOR_SIZE / length;
    for index in 0..count.min(MOST) {
        if index % each == 0 {
            let Some(at) = table.checked_add((index / each) as u64).filter(|at| *at < size) else { break };
            read(at, &mut sector)?;
        }
        let entry = &sector[index % each * length..];
        let (start, last) = (number(entry, 32, 8), number(entry, 40, 8));
        // (Its kind is all zeros if it isn't used.)
        if entry[..16] != [0; 16] && start != 0 && start <= last && last < size {
            found.push(Partition { number: index as u32 + 1, start, sectors: last - start + 1 });
        }
    }
    Ok(found)
}
