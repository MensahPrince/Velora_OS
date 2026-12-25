// ============================================================
// ext2.rs
// The ext2 filesystem: what's on the disk, and the operations on it, by
// inode number and by name within a directory. Paths, symbolic links on
// the way, locking and the disk itself are src/fs.rs's; files' contents are
// kept in memory by src/cache.rs, which reads and writes them through here
// a page at a time.
//
// Written from the format's documentation ("The Second Extended File
// System", nongnu.org/ext2-doc). In short: the disk is divided into blocks
// (1, 2 or 4 KiB), and those into groups. Each group has a bitmap of its
// blocks, a bitmap of its inodes, and a table of its inodes. An inode is a
// file, directory, symbolic link or device: its type and permissions,
// owner, size, times, how many names it has, and where its blocks are (12
// directly, then through one, two or three levels of blocks of block
// numbers). A directory is a file of (inode number, name) entries. The
// superblock and the group descriptors hold the counts of what's free.
//
// Everything but files' contents (bitmaps, inode tables, directories,
// blocks of block numbers) goes through a cache of blocks here, which is
// written to the disk by `flush`, or when it's full of changes: creating a
// file changes six blocks, mostly the same ones as the file before.
//
// The superblock says whether the volume is consistent. `flush` can mark it
// so once everything is written, and the first change after that unmarks it,
// on the disk, before anything else is written. So a machine that stops at a
// quiet moment leaves a clean disk, and one that stops in the middle leaves
// one that says it needs to be repaired: see ext2/repair.rs.
//
// Volumes with features this doesn't know are refused, as the format asks
// (ext4's extents, journals that need replaying). Directory indexes are
// ignored, which the format allows: an indexed directory is still a plain
// one, and changing it marks the index stale.
//
// This file uses nothing else of the kernel's, so that it also builds as an
// ordinary program: scripts/ext2fuzz.rs runs it on disk images on the build
// machine, doing random things and having `e2fsck` check the results.
// ============================================================

use crate::error::Error;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

#[path = "ext2/repair.rs"]
mod repair;
pub use repair::Repaired;

pub type Result<T> = core::result::Result<T, Error>;

/// The file type in a mode, and its values.
pub const S_IFMT: u16 = 0o170000;
pub const S_IFSOCK: u16 = 0o140000;
pub const S_IFLNK: u16 = 0o120000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFBLK: u16 = 0o060000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFCHR: u16 = 0o020000;
pub const S_IFIFO: u16 = 0o010000;
pub const S_ISGID: u16 = 0o2000;

/// The root directory's inode number.
pub const ROOT: u32 = 2;

/// The longest name in a directory.
pub const NAME_MAX: usize = 255;

/// The most names an inode can have, and so (each subdirectory's `..` names
/// its parent) the most subdirectories a directory can: Linux's limit.
const LINK_MAX: u16 = 32000;

const SECTOR: usize = 512;
pub const PAGE_SIZE: usize = 4096;
/// How many of an inode's 15 block numbers are of its first blocks; the
/// rest are of blocks of block numbers, one, two and three levels deep.
const DIRECT: usize = 12;
/// Where the superblock is, in bytes.
const SUPERBLOCK: usize = 1024;

/// A disk, and a clock.
pub trait Device {
    /// Read from sector `sector` on into `buffers`, one after another. Each
    /// is a whole number of 512-byte sectors.
    fn read(&mut self, sector: u64, buffers: &mut [&mut [u8]]) -> Result<()>;
    fn write(&mut self, sector: u64, buffers: &[&[u8]]) -> Result<()>;
    /// Have what's been written stored before anything that's written from
    /// now on. Without that a drive may have any of it when the power goes,
    /// whatever the order was.
    fn store(&mut self) -> Result<()>;
    fn now(&self) -> Time;
}

/// A time: seconds since 1970, and nanoseconds.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Time {
    pub seconds: i64,
    pub nanos: u32,
}

/// An inode, as programs care about it. `block` is what the format calls
/// `i_block`: where its blocks are, or a short symbolic link's target, or a
/// device's number.
#[derive(Clone, Debug, PartialEq)]
pub struct Inode {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub accessed: Time,
    pub changed: Time,
    pub modified: Time,
    /// When it was deleted, in seconds; 0 if it's in use.
    deleted: u32,
    pub links: u16,
    /// Blocks it takes, block-number blocks included, in 512-byte units.
    pub sectors: u32,
    flags: u32,
    block: [u32; 15],
    /// A block of extended attributes, which are kept but not used.
    attributes: u32,
}

/// This directory has an index (a hash tree). Cleared when it changes.
const INDEXED: u32 = 0x1000;

impl Inode {
    pub fn kind(&self) -> u16 {
        self.mode & S_IFMT
    }

    /// One that isn't on any volume, for something that's a file only in
    /// name (a terminal in /dev/pts).
    pub fn made_up(mode: u16, owner: (u32, u32), device: u64, now: Time) -> Inode {
        let mut inode = Inode {
            mode,
            uid: owner.0,
            gid: owner.1,
            size: 0,
            accessed: now,
            changed: now,
            modified: now,
            deleted: 0,
            links: 1,
            sectors: 0,
            flags: 0,
            block: [0; 15],
            attributes: 0,
        };
        inode.set_device(device);
        inode
    }

    pub fn is_dir(&self) -> bool {
        self.kind() == S_IFDIR
    }

    pub fn is_link(&self) -> bool {
        self.kind() == S_IFLNK
    }

    pub fn is_file(&self) -> bool {
        self.kind() == S_IFREG
    }

    /// A device's number, as `st_rdev` has it. Small ones are kept in the
    /// first word, 8 bits each of major and minor; others in the second.
    pub fn device(&self) -> u64 {
        if !matches!(self.kind(), S_IFCHR | S_IFBLK) {
            return 0;
        }
        let (old, new) = (self.block[0] as u64, self.block[1] as u64);
        let (major, minor) = match old {
            0 => ((new & 0xfff00) >> 8, (new & 0xff) | ((new >> 12) & 0xfff00)),
            _ => ((old >> 8) & 0xff, old & 0xff),
        };
        ((major & 0xfffff000) << 32) | ((major & 0xfff) << 8) | ((minor & 0xffffff00) << 12) | (minor & 0xff)
    }

    fn set_device(&mut self, device: u64) {
        let major = ((device >> 8) & 0xfff) | ((device >> 32) & 0xfffff000);
        let minor = (device & 0xff) | ((device >> 12) & 0xffffff00);
        if major < 256 && minor < 256 && device != 0 {
            self.block[0] = (major << 8 | minor) as u32;
        } else {
            self.block[1] = ((minor & 0xff) | (major << 8) | ((minor & 0xfff00) << 12)) as u32;
        }
    }
}

/// An entry's type, as the format numbers them, from a mode.
fn entry_type(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFREG => 1,
        S_IFDIR => 2,
        S_IFCHR => 3,
        S_IFBLK => 4,
        S_IFIFO => 5,
        S_IFSOCK => 6,
        S_IFLNK => 7,
        _ => 0,
    }
}

/// One name in a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub inode: u32,
    /// What it is, as in a mode (`S_IFDIR` and so on); 0 if the volume
    /// doesn't say in its directories.
    pub kind: u16,
}

/// Where `find` found a name: the entry's block on the disk and offset in
/// it, and the entry's before it in that block.
#[derive(Clone, Copy)]
struct Found {
    inode: u32,
    block: u32,
    offset: usize,
    previous: Option<usize>,
}

/// How big the volume is and what's free, for `statfs`.
pub struct Usage {
    pub block_size: u64,
    pub blocks: u64,
    pub free_blocks: u64,
    /// What's free less what's set aside for root.
    pub available_blocks: u64,
    pub inodes: u64,
    pub free_inodes: u64,
}

/// A block in the cache.
struct Slot {
    /// `NO_BLOCK` if it holds nothing.
    block: u32,
    dirty: bool,
    /// `Volume::clock` when it was last used.
    used: u64,
}

const NO_BLOCK: u32 = u32::MAX;

pub struct Volume<D: Device> {
    device: D,
    block_size: usize,
    first_data_block: u32,
    blocks: u32,
    blocks_per_group: u32,
    inodes: u32,
    inodes_per_group: u32,
    inode_size: usize,
    groups: u32,
    /// Directory entries say what kind of thing they name.
    typed_entries: bool,

    /// The cache: slot n's block is `buffers[n * block_size..]`.
    buffers: Vec<u8>,
    slots: Vec<Slot>,
    index: BTreeMap<u32, usize>,
    clock: u64,

    /// The superblock on the disk says the volume is consistent.
    marked_clean: bool,
    /// It said so when the volume was mounted. If not, it never will again
    /// until it's repaired.
    was_clean: bool,
    /// How many inodes have no name left but are still in use: on the disk,
    /// that's an inconsistency.
    orphans: usize,
    /// The last block allocated, and the inode it was for: the next one for
    /// the same inode should come right after it.
    last_allocated: (u32, u32),
}

fn get16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn get32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// How many bytes after the first 128 of an inode hold fields (as opposed
/// to extended attributes): none if inodes are only 128 bytes.
fn extra_size(raw: &[u8]) -> usize {
    if raw.len() > 128 { get16(raw, 128) as usize } else { 0 }
}

/// The first clear bit of `bitmap` from `start` up to `end`.
fn first_clear(bitmap: &[u8], start: u32, end: u32) -> Option<u32> {
    if start >= end {
        return None;
    }
    let mut byte = start as usize / 8;
    // The bits before `start` in its byte count as taken.
    let mut bits = bitmap[byte] | ((1u16 << (start % 8)) - 1) as u8;
    let last = (end as usize).div_ceil(8);
    if bits == 0xff {
        byte += 1;
        byte += bitmap.get(byte..last)?.iter().position(|&b| b != 0xff)?;
        bits = bitmap[byte];
    }
    let bit = byte as u32 * 8 + bits.trailing_ones();
    (bit < end).then_some(bit)
}

/// The size of an entry for a name of `length` bytes.
fn entry_size(length: usize) -> usize {
    (8 + length + 3) & !3
}

impl<D: Device> Volume<D> {
    /// Mount the volume on `device`: `None` if there isn't one, or it has
    /// features this doesn't know. Its cache of blocks takes `cache_bytes`
    /// of memory.
    pub fn mount(mut device: D, cache_bytes: usize) -> Option<Volume<D>> {
        let mut sb = [0u8; 1024];
        device.read((SUPERBLOCK / SECTOR) as u64, &mut [&mut sb]).ok()?;
        if get16(&sb, 56) != 0xEF53 {
            return None;
        }
        let revision = get32(&sb, 76);
        let (incompatible, read_only) = if revision == 0 { (0, 0) } else { (get32(&sb, 96), get32(&sb, 100)) };
        const TYPED_ENTRIES: u32 = 0x2;
        const SPARSE_SUPERBLOCKS: u32 = 0x1;
        const LARGE_FILES: u32 = 0x2;
        if incompatible & !TYPED_ENTRIES != 0 || read_only & !(SPARSE_SUPERBLOCKS | LARGE_FILES) != 0 {
            return None;
        }
        let scale = get32(&sb, 24);
        if scale > 2 {
            return None; // blocks of over 4 KiB
        }
        let block_size = 1024usize << scale;
        let (blocks, first_data_block, blocks_per_group) = (get32(&sb, 4), get32(&sb, 20), get32(&sb, 32));
        let (inodes, inodes_per_group) = (get32(&sb, 0), get32(&sb, 40));
        let inode_size = if revision == 0 { 128 } else { get16(&sb, 88) as usize };
        let bits = block_size as u32 * 8;
        if blocks <= first_data_block
            || !(1..=bits).contains(&blocks_per_group)
            || !(1..=bits).contains(&inodes_per_group)
            || !inode_size.is_power_of_two()
            || !(128..=block_size).contains(&inode_size)
        {
            return None;
        }
        let was_clean = get16(&sb, 58) & 3 == 1; // VALID, and no errors found
        let mut volume = Volume {
            device,
            block_size,
            first_data_block,
            blocks,
            blocks_per_group,
            inodes,
            inodes_per_group,
            inode_size,
            groups: (blocks - first_data_block).div_ceil(blocks_per_group),
            typed_entries: incompatible & TYPED_ENTRIES != 0,
            buffers: vec![0; cache_bytes],
            slots: Vec::with_capacity(cache_bytes / block_size),
            index: BTreeMap::new(),
            clock: 0,
            marked_clean: was_clean,
            was_clean,
            orphans: 0,
            last_allocated: (0, 0),
        };
        // The root must be a directory, or nothing below makes sense.
        volume.inode(ROOT).ok().filter(|root| root.is_dir())?;
        Some(volume)
    }

    /// Whether it had been unmounted properly when it was mounted.
    pub fn was_clean(&self) -> bool {
        self.was_clean
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn device(&mut self) -> &mut D {
        &mut self.device
    }

    /// The longest a file can be: as far as its block numbers reach, or
    /// until its size in 512-byte units doesn't fit in 32 bits.
    pub fn max_file_size(&self) -> u64 {
        let per_block = self.block_size as u64 / 4;
        let reach = DIRECT as u64 + per_block + per_block.pow(2) + per_block.pow(3);
        // The block-number blocks count too: at most one per `per_block`
        // blocks, and one per that many of those, and so on.
        let countable = (u32::MAX as u64 / (self.block_size / SECTOR) as u64) * per_block / (per_block + 2);
        reach.min(countable) * self.block_size as u64
    }

    // ------------------------------------------------------------------
    // The cache of blocks.
    // ------------------------------------------------------------------

    fn sector(&self, block: u32) -> u64 {
        block as u64 * (self.block_size / SECTOR) as u64
    }

    fn range(&self, slot: usize) -> core::ops::Range<usize> {
        slot * self.block_size..(slot + 1) * self.block_size
    }

    /// The slot that holds `block`, which is read in if it isn't there, or
    /// just given a slot if `read` is false (it's about to be replaced).
    fn slot(&mut self, block: u32, read: bool) -> Result<usize> {
        if block == 0 && self.first_data_block > 0 || block >= self.blocks {
            return Err(Error::DeviceFailed); // no block of this volume: something's corrupt
        }
        self.clock += 1;
        if let Some(&slot) = self.index.get(&block) {
            self.slots[slot].used = self.clock;
            return Ok(slot);
        }
        let slot = if self.slots.len() < self.buffers.len() / self.block_size {
            self.slots.push(Slot { block: NO_BLOCK, dirty: false, used: 0 });
            self.slots.len() - 1
        } else {
            let oldest = (0..self.slots.len()).min_by_key(|&slot| self.slots[slot].used).ok_or(Error::DeviceFailed)?;
            if self.slots[oldest].dirty {
                self.write_dirty()?; // all of them, while it's at it
            }
            self.index.remove(&self.slots[oldest].block);
            self.slots[oldest].block = NO_BLOCK;
            self.slots[oldest].used = 0;
            oldest
        };
        if read {
            let (sector, range) = (self.sector(block), self.range(slot));
            self.device.read(sector, &mut [&mut self.buffers[range]])?;
        }
        self.slots[slot] = Slot { block, dirty: false, used: self.clock };
        self.index.insert(block, slot);
        Ok(slot)
    }

    fn block(&mut self, block: u32) -> Result<&[u8]> {
        let slot = self.slot(block, true)?;
        let range = self.range(slot);
        Ok(&self.buffers[range])
    }

    /// `block`'s contents, to be changed.
    fn block_mut(&mut self, block: u32) -> Result<&mut [u8]> {
        self.unmark_clean()?;
        let slot = self.slot(block, true)?;
        self.slots[slot].dirty = true;
        let range = self.range(slot);
        Ok(&mut self.buffers[range])
    }

    /// `block`, all zeros whatever is on the disk, to be filled in.
    fn new_block(&mut self, block: u32) -> Result<&mut [u8]> {
        self.unmark_clean()?;
        let slot = self.slot(block, false)?;
        self.slots[slot].dirty = true;
        let range = self.range(slot);
        self.buffers[range.clone()].fill(0);
        Ok(&mut self.buffers[range])
    }

    /// `block` is free now: what the cache has of it mustn't be written
    /// over whatever it's used for next.
    fn forget(&mut self, block: u32) {
        if let Some(slot) = self.index.remove(&block) {
            self.slots[slot] = Slot { block: NO_BLOCK, dirty: false, used: 0 };
        }
    }

    /// Write every changed block, in order, neighbours together.
    fn write_dirty(&mut self) -> Result<()> {
        let mut dirty: Vec<(u32, usize)> =
            self.slots.iter().enumerate().filter(|(_, s)| s.dirty).map(|(slot, s)| (s.block, slot)).collect();
        dirty.sort_unstable();
        for run in dirty.chunk_by(|a, b| a.0 + 1 == b.0) {
            let size = self.block_size;
            let sector = self.sector(run[0].0);
            let buffers: Vec<&[u8]> = run.iter().map(|&(_, slot)| &self.buffers[slot * size..(slot + 1) * size]).collect();
            self.device.write(sector, &buffers)?;
            for &(_, slot) in run {
                self.slots[slot].dirty = false;
            }
        }
        Ok(())
    }

    /// Whether anything has changed that the disk hasn't got.
    pub fn has_changes(&self) -> bool {
        self.slots.iter().any(|slot| slot.dirty)
    }

    /// Whether `flush` has anything to do.
    pub fn needs_flush(&self) -> bool {
        self.has_changes() || (self.was_clean && !self.marked_clean && self.orphans == 0)
    }

    /// Write everything that's changed to the disk. With `mark_clean` (the
    /// files' contents are written too), say on the disk that the volume is
    /// consistent, if it is: not while a file without a name is in use.
    pub fn flush(&mut self, mark_clean: bool) -> Result<()> {
        self.write_dirty()?;
        if mark_clean && self.was_clean && !self.marked_clean && self.orphans == 0 {
            // It isn't before all of it is there.
            self.device.store()?;
            self.write_state(1)?;
            self.marked_clean = true;
        }
        Ok(())
    }

    fn unmark_clean(&mut self) -> Result<()> {
        if self.marked_clean {
            self.write_state(0)?;
            self.device.store()?;
            self.marked_clean = false;
        }
        Ok(())
    }

    /// Put whether the volume is consistent in the superblock, on the disk
    /// at once.
    fn write_state(&mut self, state: u16) -> Result<()> {
        let now = self.device.now().seconds as u32;
        let (block, at) = self.superblock();
        let slot = self.slot(block, true)?;
        let range = self.range(slot);
        let sb = &mut self.buffers[range.clone()];
        put16(sb, at + 58, state);
        put32(sb, at + 48, now); // last written
        let sector = self.sector(block);
        self.device.write(sector, &[&self.buffers[range]])
    }

    /// The superblock's block, and where in that it is.
    fn superblock(&self) -> (u32, usize) {
        ((SUPERBLOCK / self.block_size) as u32, SUPERBLOCK % self.block_size)
    }

    /// Add `change` to a 32-bit count in the superblock.
    fn adjust_total(&mut self, field: usize, change: i32) -> Result<()> {
        let (block, at) = self.superblock();
        let sb = self.block_mut(block)?;
        let value = get32(sb, at + field).wrapping_add_signed(change);
        put32(sb, at + field, value);
        Ok(())
    }

    // ------------------------------------------------------------------
    // Block groups: what's free.
    // ------------------------------------------------------------------

    /// Where group `group`'s descriptor is: its block, and offset in that.
    fn descriptor(&self, group: u32) -> (u32, usize) {
        let at = group as usize * 32;
        (self.first_data_block + 1 + (at / self.block_size) as u32, at % self.block_size)
    }

    /// Group `group`'s (block bitmap, inode bitmap, inode table, free
    /// blocks, free inodes).
    fn group(&mut self, group: u32) -> Result<(u32, u32, u32, u16, u16)> {
        let (block, at) = self.descriptor(group);
        let d = &self.block(block)?[at..at + 32];
        Ok((get32(d, 0), get32(d, 4), get32(d, 8), get16(d, 12), get16(d, 14)))
    }

    /// Add `change` to a 16-bit count in a group's descriptor.
    fn adjust_group(&mut self, group: u32, field: usize, change: i16) -> Result<()> {
        let (block, at) = self.descriptor(group);
        let descriptor = self.block_mut(block)?;
        let value = get16(descriptor, at + field).wrapping_add_signed(change);
        put16(descriptor, at + field, value);
        Ok(())
    }

    const FREE_BLOCKS: (usize, usize) = (12, 12); // in the superblock, in a descriptor
    const FREE_INODES: (usize, usize) = (16, 14);
    const DIRECTORIES: usize = 16;

    fn first_block(&self, group: u32) -> u32 {
        self.first_data_block + group * self.blocks_per_group
    }

    /// Take a free block, as close after `goal` as there is one.
    fn allocate_block(&mut self, goal: u32) -> Result<u32> {
        let goal = if (self.first_data_block..self.blocks).contains(&goal) { goal } else { self.first_data_block };
        let near = (goal - self.first_data_block) / self.blocks_per_group;
        // The goal's group twice: from the goal on, and at last before it.
        for step in 0..=self.groups {
            let group = (near + step) % self.groups;
            let (bitmap, _, _, free, _) = self.group(group)?;
            if free == 0 {
                continue;
            }
            let first = self.first_block(group);
            let start = if step == 0 { goal - first } else { 0 };
            let end = self.blocks_per_group.min(self.blocks - first);
            if let Some(bit) = first_clear(self.block(bitmap)?, start, end) {
                self.block_mut(bitmap)?[bit as usize / 8] |= 1 << (bit % 8);
                self.adjust_group(group, Self::FREE_BLOCKS.1, -1)?;
                self.adjust_total(Self::FREE_BLOCKS.0, -1)?;
                return Ok(first + bit);
            }
        }
        Err(Error::DiskFull)
    }

    fn free_block(&mut self, inode: &mut Inode, block: u32) -> Result<()> {
        if !(self.first_data_block..self.blocks).contains(&block) {
            return Err(Error::DeviceFailed);
        }
        let group = (block - self.first_data_block) / self.blocks_per_group;
        let bit = (block - self.first_data_block) % self.blocks_per_group;
        let bitmap = self.group(group)?.0;
        let byte = &mut self.block_mut(bitmap)?[bit as usize / 8];
        if *byte & 1 << (bit % 8) == 0 {
            return Err(Error::DeviceFailed); // free already
        }
        *byte &= !(1 << (bit % 8));
        self.adjust_group(group, Self::FREE_BLOCKS.1, 1)?;
        self.adjust_total(Self::FREE_BLOCKS.0, 1)?;
        self.forget(block);
        inode.sectors = inode.sectors.saturating_sub((self.block_size / SECTOR) as u32);
        Ok(())
    }

    /// Take a free inode: for a file, in its directory's group if there's
    /// one, so they're close; for a directory, in the group with the most
    /// free blocks, so its files have room.
    fn allocate_inode(&mut self, parent: u32, is_dir: bool) -> Result<u32> {
        let mut near = (parent - 1) / self.inodes_per_group;
        if is_dir {
            let mut most = 0;
            for group in 0..self.groups {
                let (_, _, _, blocks, inodes) = self.group(group)?;
                if inodes > 0 && blocks > most {
                    (near, most) = (group, blocks);
                }
            }
        }
        for step in 0..self.groups {
            let group = (near + step) % self.groups;
            let (_, bitmap, _, _, free) = self.group(group)?;
            if free == 0 {
                continue;
            }
            let end = self.inodes_per_group;
            if let Some(bit) = first_clear(self.block(bitmap)?, 0, end) {
                let number = group * self.inodes_per_group + bit + 1;
                if number > self.inodes {
                    continue;
                }
                self.block_mut(bitmap)?[bit as usize / 8] |= 1 << (bit % 8);
                self.adjust_group(group, Self::FREE_INODES.1, -1)?;
                self.adjust_total(Self::FREE_INODES.0, -1)?;
                if is_dir {
                    self.adjust_group(group, Self::DIRECTORIES, 1)?;
                }
                return Ok(number);
            }
        }
        Err(Error::DiskFull)
    }

    // ------------------------------------------------------------------
    // Inodes.
    // ------------------------------------------------------------------

    /// Where inode `number` is: its block, and offset in that.
    fn inode_place(&mut self, number: u32) -> Result<(u32, usize)> {
        if number == 0 || number > self.inodes {
            return Err(Error::DeviceFailed);
        }
        let table = self.group((number - 1) / self.inodes_per_group)?.2;
        let at = (number - 1) as usize % self.inodes_per_group as usize * self.inode_size;
        Ok((table + (at / self.block_size) as u32, at % self.block_size))
    }

    pub fn inode(&mut self, number: u32) -> Result<Inode> {
        let (block, at) = self.inode_place(number)?;
        let size = self.inode_size;
        let raw = &self.block(block)?[at..at + size];
        let extra = extra_size(raw);
        // A time is 32 signed bits of seconds; if there's room, 32 more hold
        // the nanoseconds and two more bits of seconds, for after 2038.
        let time = |low: usize, high: usize| {
            let more = if 128 + extra >= high + 4 { get32(raw, high) } else { 0 };
            Time { seconds: get32(raw, low) as i32 as i64 + ((more as i64 & 3) << 32), nanos: (more >> 2).min(999_999_999) }
        };
        let mode = get16(raw, 0);
        let mut inode = Inode {
            mode,
            uid: get16(raw, 2) as u32 | (get16(raw, 120) as u32) << 16,
            gid: get16(raw, 24) as u32 | (get16(raw, 122) as u32) << 16,
            size: get32(raw, 4) as u64,
            accessed: time(8, 140),
            changed: time(12, 132),
            modified: time(16, 136),
            deleted: get32(raw, 20),
            links: get16(raw, 26),
            sectors: get32(raw, 28),
            flags: get32(raw, 32),
            block: core::array::from_fn(|i| get32(raw, 40 + i * 4)),
            attributes: get32(raw, 104),
        };
        if inode.is_file() {
            inode.size |= (get32(raw, 108) as u64) << 32;
        }
        Ok(inode)
    }

    fn put_inode(&mut self, number: u32, inode: &Inode) -> Result<()> {
        let (block, at) = self.inode_place(number)?;
        let size = self.inode_size;
        let raw = &mut self.block_mut(block)?[at..at + size];
        let extra = extra_size(raw);
        put16(raw, 0, inode.mode);
        put16(raw, 2, inode.uid as u16);
        put16(raw, 120, (inode.uid >> 16) as u16);
        put16(raw, 24, inode.gid as u16);
        put16(raw, 122, (inode.gid >> 16) as u16);
        put32(raw, 4, inode.size as u32);
        for (time, low, high) in [(inode.accessed, 8, 140), (inode.changed, 12, 132), (inode.modified, 16, 136)] {
            put32(raw, low, time.seconds as u32);
            if 128 + extra >= high + 4 {
                let epoch = (time.seconds - time.seconds as i32 as i64) >> 32;
                put32(raw, high, (epoch as u32 & 3) | time.nanos << 2);
            }
        }
        put32(raw, 20, inode.deleted);
        put16(raw, 26, inode.links);
        put32(raw, 28, inode.sectors);
        put32(raw, 32, inode.flags);
        for (i, &number) in inode.block.iter().enumerate() {
            put32(raw, 40 + i * 4, number);
        }
        put32(raw, 104, inode.attributes);
        if inode.is_file() {
            put32(raw, 108, (inode.size >> 32) as u32);
        }
        Ok(())
    }

    /// The times an inode can hold: 1901 to 2038, or to 2446 where there's
    /// room for the extra bits.
    pub fn clamp_time(&self, time: Time) -> Time {
        let last = if self.inode_size > 128 { i32::MAX as i64 + (3 << 32) } else { i32::MAX as i64 };
        let nanos = if self.inode_size > 128 { time.nanos } else { 0 };
        match time.seconds {
            s if s < i32::MIN as i64 => Time { seconds: i32::MIN as i64, nanos: 0 },
            s if s > last => Time { seconds: last, nanos: 0 },
            seconds => Time { seconds, nanos },
        }
    }

    pub fn now(&self) -> Time {
        self.clamp_time(self.device.now())
    }

    /// Change inode `number` with `f`, and say it changed now.
    pub fn update(&mut self, number: u32, f: impl FnOnce(&mut Inode)) -> Result<()> {
        let mut inode = self.inode(number)?;
        inode.changed = self.now();
        f(&mut inode);
        self.put_inode(number, &inode)
    }

    // ------------------------------------------------------------------
    // A file's blocks.
    // ------------------------------------------------------------------

    /// The way to block `index` of a file: a place in the inode, then in
    /// each block of block numbers; and how many of those there are.
    fn path(&self, index: u64) -> Result<([u64; 4], usize)> {
        let per_block = self.block_size as u64 / 4;
        let mut rest = index;
        Ok(if rest < DIRECT as u64 {
            ([rest, 0, 0, 0], 1)
        } else {
            rest -= DIRECT as u64;
            if rest < per_block {
                ([12, rest, 0, 0], 2)
            } else {
                rest -= per_block;
                if rest < per_block.pow(2) {
                    ([13, rest / per_block, rest % per_block, 0], 3)
                } else {
                    rest -= per_block.pow(2);
                    if rest >= per_block.pow(3) {
                        return Err(Error::FileTooLarge);
                    }
                    ([14, rest / per_block.pow(2), rest / per_block % per_block, rest % per_block], 4)
                }
            }
        })
    }

    /// The disk block that holds block `index` of `inode` (number
    /// `number`): 0 if there's none, a hole that reads as zeros. With
    /// `allocate`, there will be; `inode` must be put back then, even after
    /// an error, since blocks of block numbers may have been added.
    fn map(&mut self, number: u32, inode: &mut Inode, index: u64, allocate: bool) -> Result<u32> {
        let (path, depth) = self.path(index)?;
        let mut parent = 0;
        for (level, &place) in path[..depth].iter().enumerate() {
            let place = place as usize;
            let mut block = if level == 0 { inode.block[place] } else { get32(self.block(parent)?, place * 4) };
            if block == 0 {
                if !allocate {
                    return Ok(0);
                }
                let before = match place {
                    0 => 0,
                    _ if level == 0 => inode.block[place - 1],
                    _ => get32(self.block(parent)?, place * 4 - 4),
                };
                let goal = match self.last_allocated {
                    (last, block) if last == number => block + 1,
                    _ if before != 0 => before + 1,
                    _ if parent != 0 => parent + 1,
                    _ => self.first_block((number - 1) / self.inodes_per_group),
                };
                block = self.allocate_block(goal)?;
                self.last_allocated = (number, block);
                inode.sectors += (self.block_size / SECTOR) as u32;
                if level + 1 < depth {
                    self.new_block(block)?;
                }
                if level == 0 {
                    inode.block[place] = block;
                } else {
                    put32(self.block_mut(parent)?, place * 4, block);
                }
            }
            parent = block;
        }
        Ok(parent)
    }

    /// Give the blocks of `inode` from `first` up to `end` that have none a
    /// place on the disk. What's there is whatever was on the disk before,
    /// so they have to be written. All of them, or after an error none.
    fn fill(&mut self, number: u32, inode: &mut Inode, first: u64, end: u64) -> Result<()> {
        let mut added = Vec::new();
        for index in first..end {
            let result = match self.map(number, inode, index, false) {
                Ok(0) => {
                    added.push(index);
                    self.map(number, inode, index, true)
                }
                found => found,
            };
            if let Err(errno) = result {
                for index in added.into_iter().rev() {
                    self.unmap(inode, index)?;
                }
                return Err(errno);
            }
        }
        Ok(())
    }

    /// Make block `index` of `inode` a hole again, and free the blocks of
    /// block numbers on the way to it that have nothing left in them.
    fn unmap(&mut self, inode: &mut Inode, index: u64) -> Result<()> {
        let (path, depth) = self.path(index)?;
        let mut blocks = [0u32; 4];
        for level in 0..depth {
            let place = path[level] as usize;
            blocks[level] = if level == 0 { inode.block[place] } else { get32(self.block(blocks[level - 1])?, place * 4) };
            if blocks[level] == 0 {
                break;
            }
        }
        for level in (0..depth).rev() {
            let block = blocks[level];
            if block == 0 {
                continue;
            }
            if level + 1 < depth && self.block(block)?.iter().any(|&byte| byte != 0) {
                break;
            }
            let place = path[level] as usize;
            if level == 0 {
                inode.block[place] = 0;
            } else {
                put32(self.block_mut(blocks[level - 1])?, place * 4, 0);
            }
            self.free_block(inode, block)?;
        }
        Ok(())
    }

    /// Free every block of `inode` from its block `first` on.
    fn free_from(&mut self, inode: &mut Inode, first: u64) -> Result<()> {
        for place in (first.min(DIRECT as u64) as usize)..DIRECT {
            if inode.block[place] != 0 {
                let block = core::mem::take(&mut inode.block[place]);
                self.free_block(inode, block)?;
            }
        }
        let per_block = self.block_size as u64 / 4;
        let mut start = DIRECT as u64;
        for level in 1..=3u32 {
            let place = DIRECT + level as usize - 1;
            let span = per_block.pow(level);
            if first < start + span && inode.block[place] != 0 {
                let keep = first.saturating_sub(start);
                let block = inode.block[place];
                self.free_tree(inode, block, level, keep)?;
                if keep == 0 {
                    inode.block[place] = 0;
                }
            }
            start += span;
        }
        Ok(())
    }

    /// Free what a block of block numbers leads to, `level` levels down,
    /// all but the first `keep` blocks of the file it covers; and itself if
    /// that's none.
    fn free_tree(&mut self, inode: &mut Inode, block: u32, level: u32, keep: u64) -> Result<()> {
        let span = (self.block_size as u64 / 4).pow(level - 1);
        let first = (keep / span) as usize;
        let numbers: Vec<u32> = self.block(block)?.chunks_exact(4).map(|n| get32(n, 0)).collect();
        for (place, &child) in numbers.iter().enumerate().skip(first) {
            if child == 0 {
                continue;
            }
            let keep_child = if place == first { keep % span } else { 0 };
            if level > 1 {
                self.free_tree(inode, child, level - 1, keep_child)?;
            } else {
                self.free_block(inode, child)?;
            }
            if keep > 0 && keep_child == 0 {
                put32(self.block_mut(block)?, place * 4, 0);
            }
        }
        if keep == 0 {
            self.free_block(inode, block)?;
        }
        Ok(())
    }

    /// Read a file's pages from page `first` on into `pages`, one after
    /// another, each PAGE_SIZE long and zeroed: holes and what's past the
    /// end are left as they are.
    pub fn read_pages(&mut self, number: u32, first: u64, pages: &mut [&mut [u8]]) -> Result<()> {
        let mut inode = self.inode(number)?;
        let block_size = self.block_size;
        let blocks = inode.size.div_ceil(block_size as u64);
        let mut index = first * (PAGE_SIZE / block_size) as u64;
        // Blocks next to each other on the disk are read together.
        let mut run: (u32, Vec<&mut [u8]>) = (0, Vec::new());
        for buffer in pages.iter_mut().flat_map(|page| page.chunks_exact_mut(block_size)) {
            let block = if index < blocks { self.map(number, &mut inode, index, false)? } else { 0 };
            index += 1;
            if !run.1.is_empty() && block != run.0 + run.1.len() as u32 {
                let sector = self.sector(run.0);
                self.device.read(sector, &mut run.1)?;
                run.1.clear();
            }
            if block != 0 {
                if block >= self.blocks {
                    return Err(Error::DeviceFailed);
                }
                if run.1.is_empty() {
                    run.0 = block;
                }
                run.1.push(buffer);
            }
        }
        if !run.1.is_empty() {
            let sector = self.sector(run.0);
            self.device.read(sector, &mut run.1)?;
        }
        Ok(())
    }

    /// Write `pages` of a file, given as (page number, PAGE_SIZE bytes) in
    /// order: those of their blocks that have a place on the disk
    /// (`allocate`). The others were never written to: they're holes.
    pub fn write_pages(&mut self, number: u32, pages: &[(u64, &[u8])]) -> Result<()> {
        let mut inode = self.inode(number)?;
        let block_size = self.block_size;
        let mut run: (u32, Vec<&[u8]>) = (0, Vec::new());
        for (page, bytes) in pages {
            for (i, buffer) in bytes.chunks_exact(block_size).enumerate() {
                let index = page * (PAGE_SIZE / block_size) as u64 + i as u64;
                let block = self.map(number, &mut inode, index, false)?;
                if block == 0 {
                    continue;
                }
                if block >= self.blocks {
                    return Err(Error::DeviceFailed);
                }
                if !run.1.is_empty() && block != run.0 + run.1.len() as u32 {
                    let sector = self.sector(run.0);
                    self.device.write(sector, &run.1)?;
                    run.1.clear();
                }
                if run.1.is_empty() {
                    run.0 = block;
                }
                run.1.push(buffer);
            }
        }
        if !run.1.is_empty() {
            let sector = self.sector(run.0);
            self.device.write(sector, &run.1)?;
        }
        Ok(())
    }

    /// Make sure bytes `start` to `end` of a file have blocks on the disk.
    /// DiskFull if there's no room for all of them, and it gets none.
    pub fn allocate(&mut self, number: u32, start: u64, end: u64) -> Result<()> {
        let mut inode = self.inode(number)?;
        let before = inode.sectors;
        let block_size = self.block_size as u64;
        let result = self.fill(number, &mut inode, start / block_size, end.div_ceil(block_size));
        if inode.sectors != before {
            self.put_inode(number, &inode)?;
        }
        result
    }

    /// Bytes `start` to `end` of a file are about to be written: make sure
    /// they have blocks, and that the file is long enough and changed now.
    /// If there's no room, DiskFull, and the file stays as it was.
    pub fn prepare_write(&mut self, number: u32, start: u64, end: u64) -> Result<()> {
        let now = self.now();
        let mut inode = self.inode(number)?;
        let block_size = self.block_size as u64;
        let result = self.fill(number, &mut inode, start / block_size, end.div_ceil(block_size));
        if result.is_ok() {
            let size = inode.size.max(end);
            self.set_size(&mut inode, size)?;
            (inode.modified, inode.changed) = (now, now);
        }
        // After an error too: blocks of block numbers that were empty
        // already may be gone.
        self.put_inode(number, &inode)?;
        result
    }

    /// Put a file's new size in its inode, and note in the superblock that
    /// there are files of 2 GiB and more if this is one.
    fn set_size(&mut self, inode: &mut Inode, size: u64) -> Result<()> {
        inode.size = size;
        if size > i32::MAX as u64 {
            let (block, at) = self.superblock();
            let features = get32(self.block(block)?, at + 100);
            if features & 2 == 0 {
                let sb = self.block_mut(block)?;
                put32(sb, at + 76, 1); // revision 1: the one with features
                put32(sb, at + 100, features | 2);
            }
        }
        Ok(())
    }

    /// Make a file `size` bytes long, freeing the blocks past that. What it
    /// grows by reads as zeros; when it's cut within a block, clearing the
    /// rest of that is up to the caller, whose cache has it.
    pub fn truncate(&mut self, number: u32, size: u64) -> Result<()> {
        let mut inode = self.inode(number)?;
        let freed = if size < inode.size {
            self.free_from(&mut inode, size.div_ceil(self.block_size as u64))
        } else {
            Ok(())
        };
        self.set_size(&mut inode, size)?;
        let now = self.now();
        (inode.modified, inode.changed) = (now, now);
        self.put_inode(number, &inode)?;
        freed
    }

    // ------------------------------------------------------------------
    // Directories.
    // ------------------------------------------------------------------

    /// The entry at `offset` in a directory's block: (inode, size, length
    /// of its name). DeviceFailed if it doesn't make sense.
    fn entry(&self, block: &[u8], offset: usize) -> Result<(u32, usize, usize)> {
        if offset + 8 > block.len() {
            return Err(Error::DeviceFailed);
        }
        let size = get16(block, offset + 4) as usize;
        let length = if self.typed_entries { block[offset + 6] as usize } else { get16(block, offset + 6) as usize };
        let inode = get32(block, offset);
        if size < 8 || size % 4 != 0 || offset + size > block.len() || (inode != 0 && 8 + length > size) {
            return Err(Error::DeviceFailed);
        }
        Ok((inode, size, length))
    }

    /// The disk blocks of directory `number`, in order.
    fn dir_blocks(&mut self, number: u32) -> Result<Vec<u32>> {
        let mut inode = self.inode(number)?;
        if !inode.is_dir() {
            return Err(Error::NotADirectory);
        }
        let mut blocks = Vec::new();
        for index in 0..inode.size / self.block_size as u64 {
            match self.map(number, &mut inode, index, false)? {
                0 => {}
                block => blocks.push(block),
            }
        }
        Ok(blocks)
    }

    fn find(&mut self, dir: u32, name: &[u8]) -> Result<Option<Found>> {
        for block in self.dir_blocks(dir)? {
            let slot = self.slot(block, true)?;
            let bytes = &self.buffers[self.range(slot)];
            let (mut offset, mut previous) = (0, None);
            while offset < bytes.len() {
                let (inode, size, length) = self.entry(bytes, offset)?;
                if inode != 0 && length == name.len() && bytes[offset + 8..offset + 8 + length] == *name {
                    return Ok(Some(Found { inode, block, offset, previous }));
                }
                previous = Some(offset);
                offset += size;
            }
        }
        Ok(None)
    }

    /// The inode `name` names in directory `dir`, if any.
    pub fn lookup(&mut self, dir: u32, name: &[u8]) -> Result<Option<u32>> {
        if name.len() > NAME_MAX {
            return Err(Error::NameTooLong);
        }
        Ok(self.find(dir, name)?.map(|found| found.inode))
    }

    /// Everything in directory `dir`, `.` and `..` too.
    pub fn list(&mut self, dir: u32) -> Result<Vec<Entry>> {
        const KINDS: [u16; 8] = [0, S_IFREG, S_IFDIR, S_IFCHR, S_IFBLK, S_IFIFO, S_IFSOCK, S_IFLNK];
        let mut entries = Vec::new();
        for block in self.dir_blocks(dir)? {
            let slot = self.slot(block, true)?;
            let bytes = &self.buffers[self.range(slot)];
            let mut offset = 0;
            while offset < bytes.len() {
                let (inode, size, length) = self.entry(bytes, offset)?;
                if inode != 0 {
                    let kind = if self.typed_entries { bytes[offset + 7] as usize } else { 0 };
                    let name = bytes[offset + 8..offset + 8 + length].to_vec();
                    entries.push(Entry { name, inode, kind: KINDS.get(kind).copied().unwrap_or(0) });
                }
                offset += size;
            }
        }
        Ok(entries)
    }

    /// Whether directory `dir` has nothing in it but `.` and `..`.
    fn is_empty(&mut self, dir: u32) -> Result<bool> {
        Ok(self.list(dir)?.iter().all(|entry| entry.name == b"." || entry.name == b".."))
    }

    /// Directory `dir` changed: its times, and its index is stale.
    fn dir_changed(&mut self, dir: u32) -> Result<()> {
        self.update(dir, |inode| {
            inode.modified = inode.changed;
            inode.flags &= !INDEXED;
        })
    }

    /// Write an entry of `size` bytes at `offset` in a directory's block.
    fn put_entry(&mut self, block: u32, offset: usize, size: usize, inode: u32, name: &[u8], mode: u16) -> Result<()> {
        let kind = if self.typed_entries { entry_type(mode) } else { 0 };
        let bytes = self.block_mut(block)?;
        put32(bytes, offset, inode);
        put16(bytes, offset + 4, size as u16);
        bytes[offset + 6] = name.len() as u8;
        bytes[offset + 7] = kind;
        bytes[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
        Ok(())
    }

    /// Add `name` for `inode` to directory `dir`, which has none by that
    /// name: in the first gap that's big enough, or in a new block.
    fn add_entry(&mut self, dir: u32, name: &[u8], inode: u32, mode: u16) -> Result<()> {
        let needed = entry_size(name.len());
        for block in self.dir_blocks(dir)? {
            let mut offset = 0;
            while offset < self.block_size {
                let slot = self.slot(block, true)?;
                let (present, size, length) = self.entry(&self.buffers[self.range(slot)], offset)?;
                // An entry's size runs to the next entry, so what it
                // doesn't need itself is a gap; an unused one is all gap.
                let own = if present == 0 { 0 } else { entry_size(length) };
                if size >= own + needed {
                    if own > 0 {
                        put16(self.block_mut(block)?, offset + 4, own as u16);
                    }
                    self.put_entry(block, offset + own, size - own, inode, name, mode)?;
                    return self.dir_changed(dir);
                }
                offset += size;
            }
        }
        let mut directory = self.inode(dir)?;
        let index = directory.size / self.block_size as u64;
        let mapped = self.map(dir, &mut directory, index, true);
        if let Ok(block) = mapped {
            directory.size += self.block_size as u64;
            self.new_block(block)?;
            self.put_entry(block, 0, self.block_size, inode, name, mode)?;
        }
        self.put_inode(dir, &directory)?;
        mapped?;
        self.dir_changed(dir)
    }

    /// Take the entry `found` out of directory `dir`: the one before it in
    /// its block grows over it, or it becomes unused if it's the first.
    fn remove_entry(&mut self, dir: u32, found: Found) -> Result<()> {
        let bytes = self.block_mut(found.block)?;
        put32(bytes, found.offset, 0);
        if let Some(previous) = found.previous {
            let size = found.offset - previous + get16(bytes, found.offset + 4) as usize;
            put16(bytes, previous + 4, size as u16);
        }
        self.dir_changed(dir)
    }

    /// Make the entry `found` of directory `dir` name `inode` instead.
    fn repoint_entry(&mut self, dir: u32, found: Found, inode: u32, mode: u16) -> Result<()> {
        let typed = self.typed_entries;
        let bytes = self.block_mut(found.block)?;
        put32(bytes, found.offset, inode);
        if typed {
            bytes[found.offset + 7] = entry_type(mode);
        }
        self.dir_changed(dir)
    }

    // ------------------------------------------------------------------
    // Making, linking and removing.
    // ------------------------------------------------------------------

    /// Check that `name` can be added to directory `dir`; its inode.
    fn check_new(&mut self, dir: u32, name: &[u8]) -> Result<Inode> {
        let parent = self.inode(dir)?;
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        if parent.links == 0 || name.is_empty() {
            return Err(Error::NotFound);
        }
        if self.lookup(dir, name)?.is_some() {
            return Err(Error::AlreadyExists);
        }
        Ok(parent)
    }

    /// Make a file, directory, device or whatever `mode` says, named `name`
    /// in directory `dir`. `device` is a device's number, and `owner` the
    /// user and group it belongs to; but the group is the directory's if
    /// that has the set-group-ID bit, which a new directory then gets too.
    pub fn create(&mut self, dir: u32, name: &[u8], mode: u16, device: u64, owner: (u32, u32)) -> Result<u32> {
        self.make(dir, name, mode, owner, |inode| inode.set_device(device), &[])
    }

    /// Make a symbolic link to `target`. A short target is kept in the inode
    /// itself, where the block numbers would be.
    pub fn symlink(&mut self, dir: u32, name: &[u8], target: &[u8], owner: (u32, u32)) -> Result<u32> {
        if target.is_empty() {
            return Err(Error::NotFound);
        }
        if target.len() >= self.block_size {
            return Err(Error::NameTooLong);
        }
        self.make(dir, name, S_IFLNK | 0o777, owner, |_| (), target)
    }

    fn make(
        &mut self,
        dir: u32,
        name: &[u8],
        mut mode: u16,
        (uid, mut gid): (u32, u32),
        set: impl FnOnce(&mut Inode),
        target: &[u8],
    ) -> Result<u32> {
        let parent = self.check_new(dir, name)?;
        let is_dir = mode & S_IFMT == S_IFDIR;
        if is_dir && parent.links >= LINK_MAX {
            return Err(Error::TooManyLinks);
        }
        if parent.mode & S_ISGID != 0 {
            gid = parent.gid;
            if is_dir {
                mode |= S_ISGID;
            }
        }
        let number = self.allocate_inode(dir, is_dir)?;
        let now = self.now();
        let mut inode = Inode {
            mode,
            uid,
            gid,
            size: 0,
            accessed: now,
            changed: now,
            modified: now,
            deleted: 0,
            links: 1,
            sectors: 0,
            flags: 0,
            block: [0; 15],
            attributes: 0,
        };
        if matches!(mode & S_IFMT, S_IFCHR | S_IFBLK) {
            set(&mut inode);
        }
        // Clear what was there before, all but the count of how many times
        // it's been used (`i_generation`).
        let (block, at) = self.inode_place(number)?;
        let size = self.inode_size;
        let raw = &mut self.block_mut(block)?[at..at + size];
        let generation = get32(raw, 100);
        raw.fill(0);
        put32(raw, 100, generation.wrapping_add(1));
        if size >= 160 {
            put16(raw, 128, 32); // the fields after the first 128 bytes
            put32(raw, 144, now.seconds as u32); // when it was made
            put32(raw, 148, ((now.seconds >> 32) as u32 & 3) | now.nanos << 2);
        }

        let filled = self.fill_new(number, &mut inode, dir, target);
        self.put_inode(number, &inode)?;
        if let Err(errno) = filled.and_then(|_| self.add_entry(dir, name, number, mode)) {
            // No room for it: as if it never was.
            self.orphans += 1;
            self.release(number)?;
            return Err(errno);
        }
        if is_dir {
            self.update(dir, |parent| parent.links += 1)?;
        }
        Ok(number)
    }

    /// What a new inode holds from the start: a directory's `.` and `..`, a
    /// symbolic link's target.
    fn fill_new(&mut self, number: u32, inode: &mut Inode, dir: u32, target: &[u8]) -> Result<()> {
        if inode.is_dir() {
            let block = self.map(number, inode, 0, true)?;
            self.new_block(block)?;
            self.put_entry(block, 0, 12, number, b".", S_IFDIR)?;
            self.put_entry(block, 12, self.block_size - 12, dir, b"..", S_IFDIR)?;
            inode.size = self.block_size as u64;
            inode.links = 2;
        } else if inode.is_link() {
            inode.size = target.len() as u64;
            if target.len() < 60 {
                let mut bytes = [0u8; 60];
                bytes[..target.len()].copy_from_slice(target);
                inode.block = core::array::from_fn(|i| get32(&bytes, i * 4));
            } else {
                let block = self.map(number, inode, 0, true)?;
                self.new_block(block)?[..target.len()].copy_from_slice(target);
            }
        }
        Ok(())
    }

    /// Where symbolic link `number` points.
    pub fn read_link(&mut self, number: u32) -> Result<Vec<u8>> {
        let mut inode = self.inode(number)?;
        if !inode.is_link() {
            return Err(Error::InvalidArgument);
        }
        let length = inode.size as usize;
        if self.short_link(&inode) {
            let bytes: Vec<u8> = inode.block.iter().flat_map(|word| word.to_le_bytes()).collect();
            return Ok(bytes.get(..length).ok_or(Error::DeviceFailed)?.to_vec());
        }
        let block = self.map(number, &mut inode, 0, false)?;
        Ok(self.block(block)?.get(..length).ok_or(Error::DeviceFailed)?.to_vec())
    }

    /// Whether a symbolic link's target is in the inode: it takes no blocks
    /// (one for extended attributes doesn't count).
    fn short_link(&self, inode: &Inode) -> bool {
        let attributes = if inode.attributes != 0 { (self.block_size / SECTOR) as u32 } else { 0 };
        inode.sectors <= attributes
    }

    /// Give inode `number` another name.
    pub fn link(&mut self, number: u32, dir: u32, name: &[u8]) -> Result<()> {
        self.check_new(dir, name)?;
        let inode = self.inode(number)?;
        match inode.links {
            _ if inode.is_dir() => return Err(Error::NotPermitted),
            0 => return Err(Error::NotFound),
            LINK_MAX.. => return Err(Error::TooManyLinks),
            _ => {}
        }
        self.add_entry(dir, name, number, inode.mode)?;
        self.update(number, |inode| inode.links += 1)
    }

    /// Take away one of inode `number`'s names. If that was the last,
    /// returns it: it must be given to `release` once nothing uses it.
    fn drop_link(&mut self, number: u32) -> Result<Option<u32>> {
        let mut left = 0;
        self.update(number, |inode| {
            inode.links = inode.links.saturating_sub(1);
            left = inode.links;
        })?;
        if left > 0 {
            return Ok(None);
        }
        self.orphans += 1;
        Ok(Some(number))
    }

    /// Remove `name` from directory `dir`: the inode, if that was its last
    /// name (see `drop_link`).
    pub fn unlink(&mut self, dir: u32, name: &[u8]) -> Result<Option<u32>> {
        let found = self.find(dir, name)?.ok_or(Error::NotFound)?;
        if self.inode(found.inode)?.is_dir() {
            return Err(Error::IsADirectory);
        }
        self.remove_entry(dir, found)?;
        self.drop_link(found.inode)
    }

    /// Remove the empty directory `name` from directory `dir`.
    pub fn rmdir(&mut self, dir: u32, name: &[u8]) -> Result<()> {
        let found = self.find(dir, name)?.ok_or(Error::NotFound)?;
        if !self.is_empty(found.inode)? {
            return Err(Error::NotEmpty); // or NotADirectory, from `list`
        }
        self.remove_entry(dir, found)?;
        self.remove_dir(found.inode, dir)
    }

    /// Free directory `number`, which was in `parent` and isn't any more.
    fn remove_dir(&mut self, number: u32, parent: u32) -> Result<()> {
        self.update(parent, |inode| inode.links = inode.links.saturating_sub(1))?; // its `..`
        self.orphans += 1;
        self.release(number)
    }

    /// Free an inode without a name, and its blocks.
    pub fn release(&mut self, number: u32) -> Result<()> {
        self.orphans = self.orphans.saturating_sub(1);
        let mut inode = self.inode(number)?;
        let has_blocks = matches!(inode.kind(), S_IFREG | S_IFDIR) || (inode.is_link() && !self.short_link(&inode));
        let mut result = if has_blocks { self.free_from(&mut inode, 0) } else { Ok(()) };
        if inode.attributes != 0 {
            result = result.and(self.release_attributes(&mut inode));
        }
        inode.links = 0;
        inode.size = 0;
        inode.deleted = (self.device.now().seconds as u32).max(1);
        self.put_inode(number, &inode)?;

        let group = (number - 1) / self.inodes_per_group;
        let bit = (number - 1) % self.inodes_per_group;
        let bitmap = self.group(group)?.1;
        self.block_mut(bitmap)?[bit as usize / 8] &= !(1 << (bit % 8));
        self.adjust_group(group, Self::FREE_INODES.1, 1)?;
        self.adjust_total(Self::FREE_INODES.0, 1)?;
        if inode.is_dir() {
            self.adjust_group(group, Self::DIRECTORIES, -1)?;
        }
        result
    }

    /// Give up an inode's block of extended attributes, which inodes with
    /// the same ones share: it's freed with its last user.
    fn release_attributes(&mut self, inode: &mut Inode) -> Result<()> {
        let block = core::mem::take(&mut inode.attributes);
        let users = get32(self.block(block)?, 4);
        if users > 1 {
            put32(self.block_mut(block)?, 4, users - 1);
            inode.sectors = inode.sectors.saturating_sub((self.block_size / SECTOR) as u32);
            return Ok(());
        }
        self.free_block(inode, block)
    }

    // ------------------------------------------------------------------
    // Renaming.
    // ------------------------------------------------------------------

    /// Whether directory `dir` is `ancestor` or somewhere in it.
    fn is_inside(&mut self, mut dir: u32, ancestor: u32) -> Result<bool> {
        // As many steps as there are inodes: a corrupt disk could have a
        // loop.
        for _ in 0..self.inodes {
            if dir == ancestor {
                return Ok(true);
            }
            if dir == ROOT {
                return Ok(false);
            }
            dir = self.find(dir, b"..")?.ok_or(Error::DeviceFailed)?.inode;
        }
        Err(Error::DeviceFailed)
    }

    /// Directory `number` moved from directory `from` to `to`: its `..`,
    /// which counts as one of their names, follows.
    fn reparent(&mut self, number: u32, from: u32, to: u32) -> Result<()> {
        if from == to {
            return Ok(());
        }
        let dotdot = self.find(number, b"..")?.ok_or(Error::DeviceFailed)?;
        put32(self.block_mut(dotdot.block)?, dotdot.offset, to);
        self.update(from, |inode| inode.links = inode.links.saturating_sub(1))?;
        self.update(to, |inode| inode.links += 1)
    }

    /// Rename `from` in directory `from_dir` to `to` in `to_dir`, replacing
    /// what's there (AlreadyExists instead, with `keep`): a file by a file, an
    /// empty directory by a directory. There is no moment without a `to`.
    /// Returns the replaced file's inode if that was its last name (see
    /// `drop_link`). If both name the same inode, nothing happens.
    pub fn rename(&mut self, from_dir: u32, from: &[u8], to_dir: u32, to: &[u8], keep: bool) -> Result<Option<u32>> {
        let source = self.find(from_dir, from)?.ok_or(Error::NotFound)?;
        let target = self.find(to_dir, to)?;
        if keep && target.is_some() {
            return Err(Error::AlreadyExists);
        }
        if target.is_some_and(|target| target.inode == source.inode) {
            return Ok(None);
        }
        let moved = self.inode(source.inode)?;
        if moved.is_dir() && self.is_inside(to_dir, source.inode)? {
            return Err(Error::InvalidArgument);
        }
        let mut replaced = None;
        if let Some(target) = target {
            let old = self.inode(target.inode)?;
            match (moved.is_dir(), old.is_dir()) {
                (true, false) => return Err(Error::NotADirectory),
                (false, true) => return Err(Error::IsADirectory),
                (true, true) if !self.is_empty(target.inode)? => return Err(Error::NotEmpty),
                _ => {}
            }
            self.repoint_entry(to_dir, target, source.inode, moved.mode)?;
            if old.is_dir() {
                self.remove_dir(target.inode, to_dir)?;
            } else {
                replaced = self.drop_link(target.inode)?;
            }
        } else {
            let parent = self.check_new(to_dir, to)?;
            if moved.is_dir() && from_dir != to_dir && parent.links >= LINK_MAX {
                return Err(Error::TooManyLinks);
            }
            self.add_entry(to_dir, to, source.inode, moved.mode)?;
        }
        // Found again: the new entry may have gone in just before it.
        let source = self.find(from_dir, from)?.ok_or(Error::DeviceFailed)?;
        self.remove_entry(from_dir, source)?;
        if moved.is_dir() {
            self.reparent(source.inode, from_dir, to_dir)?;
        }
        self.update(source.inode, |_| ())?;
        Ok(replaced)
    }

    /// Swap what two names name. Neither can be inside the other.
    pub fn exchange(&mut self, a_dir: u32, a: &[u8], b_dir: u32, b: &[u8]) -> Result<()> {
        let first = self.find(a_dir, a)?.ok_or(Error::NotFound)?;
        let second = self.find(b_dir, b)?.ok_or(Error::NotFound)?;
        if first.inode == second.inode {
            return Ok(());
        }
        let (x, y) = (self.inode(first.inode)?, self.inode(second.inode)?);
        if x.is_dir() && self.is_inside(b_dir, first.inode)? || y.is_dir() && self.is_inside(a_dir, second.inode)? {
            return Err(Error::InvalidArgument);
        }
        self.repoint_entry(a_dir, first, second.inode, y.mode)?;
        self.repoint_entry(b_dir, second, first.inode, x.mode)?;
        if x.is_dir() {
            self.reparent(first.inode, a_dir, b_dir)?;
        }
        if y.is_dir() {
            self.reparent(second.inode, b_dir, a_dir)?;
        }
        self.update(first.inode, |_| ())?;
        self.update(second.inode, |_| ())
    }

    // ------------------------------------------------------------------

    /// How much there is and how much is free. As on Linux, what the
    /// filesystem itself takes isn't counted.
    pub fn usage(&mut self) -> Result<Usage> {
        let (block, at) = self.superblock();
        let sb = &self.block(block)?[at..at + 1024];
        let (reserved, free_blocks, free_inodes) = (get32(sb, 8), get32(sb, 12), get32(sb, 16));
        let sparse = get32(sb, 76) > 0 && get32(sb, 100) & 1 != 0;
        let descriptors = (self.groups as usize * 32).div_ceil(self.block_size) as u32;
        let table = (self.inodes_per_group as usize * self.inode_size).div_ceil(self.block_size) as u32;
        // Copies of the superblock and descriptors: in every group, or only
        // in 0, 1 and the powers of 3, 5 and 7.
        let power = |group: u32, base: u32| {
            let mut n = base;
            while n < group {
                n = n.saturating_mul(base);
            }
            n == group
        };
        let copies = (0..self.groups).filter(|&g| !sparse || g < 2 || [3, 5, 7].iter().any(|&b| power(g, b))).count() as u32;
        let own = self.first_data_block + copies * (1 + descriptors) + self.groups * (2 + table);
        Ok(Usage {
            block_size: self.block_size as u64,
            blocks: self.blocks.saturating_sub(own) as u64,
            free_blocks: free_blocks as u64,
            available_blocks: free_blocks.saturating_sub(reserved) as u64,
            inodes: self.inodes as u64,
            free_inodes: free_inodes as u64,
        })
    }
}
