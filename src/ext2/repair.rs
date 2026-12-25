// ============================================================
// ext2/repair.rs
// Making a volume consistent again that wasn't unmounted: a stick pulled
// out, or a PC that lost its power. It does the part of `e2fsck` that a
// sudden stop makes necessary, before anything else uses the volume.
//
// What was being written arrived in any order, or not at all. So nothing is
// believed but the files that can be reached: from the root down, every
// name is looked at, and every block that belongs to something is noted.
// From that, what's free is worked out anew.
//
//   - a name without a file, or one that makes no sense, goes;
//   - a block that two files claim is copied, so each has its own;
//   - a file without a name gets one in /lost+found, if there's
//     anything in it;
//   - counts are put right: names, blocks, and what's free.
//
// `scripts/ext2crash.rs` stops the driver at random places, on the build
// machine, and has `e2fsck` check what this makes of it.
// ============================================================

use super::*;
use alloc::collections::BTreeSet;
use alloc::format;

/// What had to be done, to say so.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Repaired {
    /// Files and directories that are in /lost+found now.
    pub found: usize,
    /// Names that led to nothing.
    pub names: usize,
    /// Blocks that two files had.
    pub shared: usize,
}

/// Where a file says where a block is: in the inode, or in a block of block
/// numbers.
#[derive(Clone, Copy)]
enum Pointer {
    Inode(usize),
    Block(u32, usize),
}

/// What's known of an inode that's in use.
#[derive(Default)]
struct Seen {
    /// How many names lead to it.
    names: u32,
    /// How many directories are in it.
    directories: u32,
    is_dir: bool,
}

struct Work {
    /// A bit for each block that's in use.
    used: Vec<u8>,
    seen: BTreeMap<u32, Seen>,
    /// The file, its pointer, and the block that another one has too.
    copies: Vec<(u32, Pointer, u32)>,
    /// Blocks of extended attributes, and how many inodes have them.
    attributes: BTreeMap<u32, u32>,
    /// Directories' blocks that aren't there.
    holes: Vec<(u32, u64)>,
    /// Names of directories that say they belong elsewhere: the directory
    /// the name is in, its block, where in that, and what it leads to.
    doubtful: Vec<(u32, u32, usize, u32)>,
    done: Repaired,
}

const RESERVED: u32 = 11;
const DOT: usize = 12;
const ATTRIBUTES: u32 = 0xEA02_0000;

impl<D: Device> Volume<D> {
    /// Put everything right, and say that the volume is consistent. Before
    /// it's used.
    pub fn repair(&mut self) -> Result<Repaired> {
        let mut work = Work {
            used: vec![0; self.blocks.div_ceil(8) as usize],
            seen: BTreeMap::new(),
            copies: Vec::new(),
            attributes: BTreeMap::new(),
            holes: Vec::new(),
            doubtful: Vec::new(),
            done: Repaired::default(),
        };
        let first_inode = self.note_structures(&mut work)?;
        if !self.look_at(&mut work, ROOT)? {
            return Err(Error::DeviceFailed); // no root: this is beyond it
        }
        self.walk(&mut work, ROOT, ROOT)?;
        // One that has no better name keeps the one there is.
        while let Some((dir, block, offset, number)) = work.doubtful.pop() {
            if work.seen.contains_key(&number) || !self.look_at(&mut work, number)? {
                put32(self.block_mut(block)?, offset, 0);
                work.done.names += 1;
                continue;
            }
            if self.typed_entries {
                self.block_mut(block)?[offset + 7] = entry_type(S_IFDIR);
            }
            work.seen.entry(number).or_default().names += 1;
            work.seen.entry(dir).or_default().directories += 1;
            self.walk(&mut work, number, dir)?;
        }
        let lost = self.find_lost(&mut work, first_inode)?;
        self.write_free(&mut work, first_inode)?;
        self.write_counts(&work)?;
        self.fill_holes(&mut work)?;
        self.copy_shared(&mut work)?;
        self.name_lost(&mut work, lost)?;
        // Everything's there before it says so.
        self.write_dirty()?;
        self.was_clean = true;
        self.marked_clean = false;
        self.orphans = 0;
        self.flush(true)?;
        Ok(work.done)
    }

    // ---- What isn't files ----

    /// Note the blocks that hold the volume's own structures. Returns the
    /// first inode that isn't set aside.
    fn note_structures(&mut self, work: &mut Work) -> Result<u32> {
        let (block, at) = self.superblock();
        let sb = &self.block(block)?[at..];
        let (compatible, read_only) = (get32(sb, 92), get32(sb, 100));
        let first_inode = if get32(sb, 76) == 0 { RESERVED } else { get32(sb, 84).max(RESERVED) };
        const ROOM_TO_GROW: u32 = 0x10;
        let room = if compatible & ROOM_TO_GROW != 0 { get16(sb, 206) as u32 } else { 0 };
        let sparse = read_only & 1 != 0;
        let descriptors = (self.groups * 32).div_ceil(self.block_size as u32);
        let table = (self.inodes_per_group * self.inode_size as u32).div_ceil(self.block_size as u32);
        for block in 0..self.first_data_block {
            self.note(work, block);
        }
        for group in 0..self.groups {
            let first = self.first_block(group);
            if !sparse || has_copy(group) {
                for block in first..first + 1 + descriptors + room {
                    self.note(work, block);
                }
            }
            let (blocks, inodes, start, ..) = self.group(group)?;
            for block in [blocks, inodes].into_iter().chain(start..start.saturating_add(table)) {
                if !(self.first_data_block..self.blocks).contains(&block) {
                    return Err(Error::DeviceFailed);
                }
                self.note(work, block);
            }
        }
        // Those set aside, like the one that keeps the room to grow. Its
        // blocks are partly the ones above.
        for number in (1..first_inode).filter(|number| *number != ROOT) {
            let inode = self.inode(number)?;
            if inode.links > 0 || inode.block != [0; 15] {
                for (index, block) in inode.block.into_iter().enumerate() {
                    self.note_tree(work, block, index.saturating_sub(DIRECT - 1))?;
                }
            }
        }
        Ok(first_inode)
    }

    fn note(&self, work: &mut Work, block: u32) {
        if block < self.blocks {
            work.used[block as usize / 8] |= 1 << (block % 8);
        }
    }

    fn note_tree(&mut self, work: &mut Work, block: u32, level: usize) -> Result<()> {
        if !(self.first_data_block..self.blocks).contains(&block) || block == 0 {
            return Ok(());
        }
        self.note(work, block);
        if level > 0 {
            for below in self.numbers(block)? {
                self.note_tree(work, below, level - 1)?;
            }
        }
        Ok(())
    }

    fn numbers(&mut self, block: u32) -> Result<Vec<u32>> {
        Ok(self.block(block)?.chunks_exact(4).map(|bytes| get32(bytes, 0)).collect())
    }

    // ---- Files ----

    /// Note that inode `number` is in use, with all its blocks. False if
    /// there's no file in it that makes sense. Only once for each.
    fn look_at(&mut self, work: &mut Work, number: u32) -> Result<bool> {
        let mut inode = self.inode(number)?;
        if inode.links == 0 || entry_type(inode.mode) == 0 || !self.link_makes_sense(&inode)? {
            return Ok(false);
        }
        let before = inode.clone();
        let block_size = self.block_size as u64;
        if inode.is_dir() {
            // (Whole blocks, and at least one.)
            inode.size = inode.size.div_ceil(block_size).max(1) * block_size;
            inode.flags &= !INDEXED;
        }
        inode.deleted = 0;
        let mut count = 0;
        let has_blocks = matches!(inode.kind(), S_IFREG | S_IFDIR) || (inode.is_link() && !self.short_link(&inode));
        if has_blocks {
            let end = inode.size.div_ceil(block_size);
            let mut first = 0;
            for place in 0..inode.block.len() {
                let level = place.saturating_sub(DIRECT - 1);
                let covers = (block_size / 4).pow(level as u32);
                let pointer = Pointer::Inode(place);
                let (keep, blocks) = self.claim(work, number, &inode, inode.block[place], level, first, end, pointer)?;
                if !keep {
                    inode.block[place] = 0;
                }
                count += blocks;
                first += covers;
            }
        }
        if inode.is_link() && has_blocks && inode.block[0] == 0 {
            return Ok(false); // where it leads to was something else's
        }
        if inode.attributes != 0 {
            let block = inode.attributes;
            let known = work.attributes.contains_key(&block);
            let fits = (self.first_data_block..self.blocks).contains(&block) && (known || !work.is_used(block)) && get32(self.block(block)?, 0) == ATTRIBUTES;
            if fits {
                self.note(work, block);
                *work.attributes.entry(block).or_default() += 1;
                count += 1;
            } else {
                inode.attributes = 0;
            }
        }
        // (A short link has none: that's how one tells.)
        inode.sectors = count * (self.block_size / SECTOR) as u32;
        if inode.is_dir() && !self.close_gaps(work, number, &mut inode)? {
            return Ok(false);
        }
        if inode != before {
            self.put_inode(number, &inode)?;
        }
        work.seen.insert(number, Seen { is_dir: inode.is_dir(), ..Seen::default() });
        Ok(true)
    }

    /// A directory can't have blocks missing: those after them move up.
    /// (There may be no free block to put there.) False if it has none.
    fn close_gaps(&mut self, work: &mut Work, number: u32, inode: &mut Inode) -> Result<bool> {
        let count = inode.size / self.block_size as u64;
        let mut there = Vec::new();
        let mut missing = Vec::new();
        for index in 0..count {
            match self.map(number, inode, index, false)? {
                0 => missing.push(index),
                block => there.push(block),
            }
        }
        if there.is_empty() || missing.is_empty() {
            return Ok(!there.is_empty());
        }
        if inode.block[DIRECT + 1..] != [0, 0] {
            // One with thousands of names. That's for later.
            work.holes.extend(missing.into_iter().map(|index| (number, index)));
            return Ok(true);
        }
        inode.size = there.len() as u64 * self.block_size as u64;
        let direct = there.len().min(DIRECT);
        inode.block[..DIRECT].fill(0);
        inode.block[..direct].copy_from_slice(&there[..direct]);
        let numbers = inode.block[DIRECT];
        if numbers != 0 && there.len() > DIRECT {
            let bytes = self.new_block(numbers)?;
            for (index, block) in there[DIRECT..].iter().enumerate() {
                put32(bytes, index * 4, *block);
            }
        } else if numbers != 0 {
            work.used[numbers as usize / 8] &= !(1 << (numbers % 8));
            self.forget(numbers);
            inode.block[DIRECT] = 0;
            inode.sectors -= (self.block_size / SECTOR) as u32;
        }
        Ok(true)
    }

    /// Whether a symbolic link leads somewhere, if it's one.
    fn link_makes_sense(&mut self, inode: &Inode) -> Result<bool> {
        if !inode.is_link() {
            return Ok(true);
        }
        let size = inode.size as usize;
        let bytes: Vec<u8> = if self.short_link(inode) {
            inode.block.iter().flat_map(|word| word.to_le_bytes()).collect()
        } else if (self.first_data_block..self.blocks).contains(&inode.block[0]) && inode.block[0] != 0 {
            self.block(inode.block[0])?.to_vec()
        } else {
            return Ok(false);
        };
        Ok(size > 0 && size < bytes.len() && bytes.iter().position(|byte| *byte == 0) == Some(size))
    }

    /// Note `block` of file `number`, and what's below it if it's one of
    /// block numbers, as `level` says. It holds the file from block `first`
    /// on, which ends at `end`. Whether it stays, and how many blocks that
    /// takes.
    #[allow(clippy::too_many_arguments)]
    fn claim(&mut self, work: &mut Work, number: u32, inode: &Inode, block: u32, level: usize, first: u64, end: u64, pointer: Pointer) -> Result<(bool, u32)> {
        if block == 0 {
            return Ok((true, 0));
        }
        if first >= end || !(self.first_data_block..self.blocks).contains(&block) {
            return Ok((false, 0));
        }
        if work.is_used(block) {
            // Contents can be had twice. The way to them can't be told from
            // something else's.
            if level > 0 || !inode.is_file() {
                return Ok((false, 0));
            }
            work.copies.push((number, pointer, block));
            work.done.shared += 1;
            return Ok((false, 0));
        }
        // A block of numbers that has been given to something else, whose
        // contents arrived, would lead to anybody's blocks.
        if level > 0 && !self.numbers(block)?.iter().all(|below| *below == 0 || (self.first_data_block..self.blocks).contains(below)) {
            return Ok((false, 0));
        }
        self.note(work, block);
        let mut count = 1;
        if level > 0 {
            let covers = (self.block_size as u64 / 4).pow(level as u32 - 1);
            for (index, below) in self.numbers(block)?.into_iter().enumerate() {
                let from = first + index as u64 * covers;
                let (keep, blocks) = self.claim(work, number, inode, below, level - 1, from, end, Pointer::Block(block, index))?;
                if !keep {
                    put32(self.block_mut(block)?, index * 4, 0);
                }
                count += blocks;
            }
        }
        Ok((true, count))
    }

    // ---- Directories ----

    /// Look at everything in directory `top`, whose parent is `parent`, and
    /// at all that's below it.
    fn walk(&mut self, work: &mut Work, top: u32, parent: u32) -> Result<()> {
        let mut left = vec![(top, parent)];
        while let Some((dir, parent)) = left.pop() {
            let mut names: BTreeSet<Vec<u8>> = BTreeSet::new();
            let mut inode = self.inode(dir)?;
            for index in 0..inode.size / self.block_size as u64 {
                let block = self.map(dir, &mut inode, index, false)?;
                if block == 0 {
                    continue; // filled in later
                }
                self.tidy(block, index == 0, dir, parent)?;
                let mut offset = if index == 0 { DOT * 2 } else { 0 };
                // (`tidy` has left nothing that doesn't make sense.)
                while offset < self.block_size {
                    let bytes = self.block(block)?.to_vec();
                    let (number, size, length) = self.entry(&bytes, offset)?;
                    let name = &bytes[offset + 8..offset + 8 + if number == 0 { 0 } else { length }];
                    let good = number != 0 && self.is_name(number, name, &names);
                    if good && !work.seen.contains_key(&number) && self.belongs_elsewhere(number, dir)? {
                        names.insert(name.to_vec());
                        work.doubtful.push((dir, block, offset, number));
                    } else if number != 0 && !(good && self.visit(work, dir, number, name, &mut names, &mut left)?) {
                        put32(self.block_mut(block)?, offset, 0);
                        work.done.names += 1;
                    } else if number != 0 && self.typed_entries {
                        let kind = entry_type(self.inode(number)?.mode);
                        if bytes[offset + 7] != kind {
                            self.block_mut(block)?[offset + 7] = kind;
                        }
                    }
                    offset += size;
                }
            }
        }
        Ok(())
    }

    /// Whether an entry with this name can lead to `number`, in a directory
    /// that has `names` already.
    fn is_name(&self, number: u32, name: &[u8], names: &BTreeSet<Vec<u8>>) -> bool {
        let good = !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0);
        good && (RESERVED..=self.inodes).contains(&number) && !names.contains(name)
    }

    /// Whether `number` is a directory that says it's in another than `dir`.
    /// The block of a new directory may not have arrived, and then it has
    /// the names of whatever was there before.
    fn belongs_elsewhere(&mut self, number: u32, dir: u32) -> Result<bool> {
        let inode = self.inode(number)?;
        let first = inode.block[0];
        if !inode.is_dir() || inode.links == 0 || !(self.first_data_block.max(1)..self.blocks).contains(&first) {
            return Ok(false);
        }
        let bytes = self.block(first)?;
        Ok(get32(bytes, 0) == number && bytes[DOT + 8..DOT + 10] == *b".." && get32(bytes, DOT) != dir)
    }

    /// A name in directory `dir`: whether it can stay. If it leads to
    /// something new, that's looked at.
    fn visit(&mut self, work: &mut Work, dir: u32, number: u32, name: &[u8], names: &mut BTreeSet<Vec<u8>>, left: &mut Vec<(u32, u32)>) -> Result<bool> {
        let new = !work.seen.contains_key(&number);
        if new && !self.look_at(work, number)? {
            return Ok(false);
        }
        let Some(seen) = work.seen.get_mut(&number) else { return Ok(false) };
        if seen.is_dir && !new {
            return Ok(false); // a directory is in one place
        }
        seen.names += 1;
        if seen.is_dir {
            left.push((number, dir));
            work.seen.entry(dir).or_default().directories += 1;
        }
        names.insert(name.to_vec());
        Ok(true)
    }

    /// Have the entries in a directory's block make sense: from the first
    /// that doesn't on, there are none. The first block of a directory has
    /// itself and its parent at the start.
    fn tidy(&mut self, block: u32, is_first: bool, dir: u32, parent: u32) -> Result<()> {
        let bytes = self.block(block)?.to_vec();
        let start = if is_first { DOT * 2 } else { 0 };
        if is_first {
            // Exactly as this driver and mke2fs make them, or they're made
            // anew, if it's really this directory's.
            let own = get32(&bytes, 0) == dir && bytes[8] == b'.' && self.entry(&bytes, 0).is_ok_and(|(_, size, length)| (size, length) == (DOT, 1));
            let up = own && bytes[DOT + 8..DOT + 10] == *b".." && self.entry(&bytes, DOT).is_ok_and(|(_, size, length)| size >= DOT && length == 2);
            let next = get16(&bytes, DOT + 4) as usize;
            if !up {
                let size = self.block_size;
                self.new_block(block)?;
                self.put_entry(block, 0, DOT, dir, b".", S_IFDIR)?;
                return self.put_entry(block, DOT, size - DOT, parent, b"..", S_IFDIR).and(self.part(block, size));
            }
            if get32(&bytes, DOT) != parent {
                put32(self.block_mut(block)?, DOT, parent);
            }
            if next != DOT {
                self.part(block, next + DOT)?;
            }
        }
        let bytes = self.block(block)?.to_vec();
        let mut offset = start;
        while offset < bytes.len() {
            match self.entry(&bytes, offset) {
                Ok((_, size, _)) => offset += size,
                Err(_) => {
                    let size = bytes.len() - offset;
                    let bytes = self.block_mut(block)?;
                    bytes[offset..].fill(0);
                    put16(bytes, offset + 4, size as u16);
                    break;
                }
            }
        }
        Ok(())
    }

    /// Have the parent's entry end where its name does, and an empty one
    /// after it, up to `end`.
    fn part(&mut self, block: u32, end: usize) -> Result<()> {
        let bytes = self.block_mut(block)?;
        put16(bytes, DOT + 4, DOT as u16);
        if end > DOT * 2 {
            bytes[DOT * 2..DOT * 2 + 8].fill(0);
            put16(bytes, DOT * 2 + 4, (end - DOT * 2) as u16);
        }
        Ok(())
    }

    // ---- Files without a name ----

    /// Those that nothing led to, and that have something in them. The
    /// others are cleared. Of a directory with others in
    /// it, only itself.
    fn find_lost(&mut self, work: &mut Work, first_inode: u32) -> Result<Vec<u32>> {
        let (mut lost, mut nothing) = (Vec::new(), Vec::new());
        let each = (self.block_size / self.inode_size) as u32;
        for group in 0..self.groups {
            let bitmap = self.group(group)?.1;
            let bitmap = self.block(bitmap)?.to_vec();
            let marked = |bit: u32| bitmap[bit as usize / 8] & 1 << (bit % 8) != 0;
            let last = (0..self.inodes_per_group).rev().find(|bit| marked(*bit)).unwrap_or(0);
            // The bitmap may be older than what's in the table. New ones
            // take the first that's free, so where none has ever been used
            // for a while, there are no more.
            const A_WHILE: u32 = 8;
            let mut unused = 0;
            for start in (0..self.inodes_per_group).step_by(each as usize) {
                unused += 1;
                let first = group * self.inodes_per_group + start + 1;
                for number in first..first + each {
                    if number < first_inode || number > self.inodes || work.seen.contains_key(&number) {
                        unused = 0;
                        continue;
                    }
                    let inode = self.inode(number)?;
                    if inode.mode != 0 || inode.deleted != 0 {
                        unused = 0;
                    }
                    if inode.links > 0 {
                        lost.push((number, inode));
                    } else if inode.mode != 0 && inode.deleted == 0 {
                        nothing.push(number);
                    }
                }
                if unused >= A_WHILE && start > last {
                    break;
                }
            }
        }
        // Without anything in it, it isn't missed.
        let block_size = self.block_size as u64;
        lost.retain(|(number, inode)| {
            let keep = inode.is_dir() || (inode.is_file() && inode.size > 0 && inode.sectors as u64 * SECTOR as u64 >= block_size);
            if !keep {
                nothing.push(*number);
            }
            keep
        });
        let mut lost: Vec<(u32, bool)> = lost.into_iter().map(|(number, inode)| (number, inode.is_dir())).collect();
        // What's in a lost directory comes back with it.
        let mut inside = BTreeSet::new();
        for &(dir, _) in lost.iter().filter(|(_, is_dir)| *is_dir) {
            for block in self.dir_blocks(dir).unwrap_or_default() {
                let Ok(bytes) = self.block(block).map(|bytes| bytes.to_vec()) else { continue };
                let mut offset = 0;
                while offset < bytes.len()
                    && let Ok((number, size, length)) = self.entry(&bytes, offset)
                {
                    let name = &bytes[offset + 8..(offset + 8 + length).min(bytes.len())];
                    if number != dir && name != b".." {
                        inside.insert(number);
                    }
                    offset += size;
                }
            }
        }
        // (Those in a circle have only each other: they come last.)
        lost.sort_by_key(|(number, is_dir)| (inside.contains(number), !is_dir, *number));
        let mut tops = Vec::new();
        for (number, is_dir) in lost {
            if work.seen.contains_key(&number) {
                continue;
            }
            if !self.look_at(work, number)? {
                nothing.push(number);
                continue;
            }
            if is_dir {
                self.walk(work, number, ROOT)?;
            }
            tops.push(number);
        }
        for number in nothing.into_iter().filter(|number| !work.seen.contains_key(number)) {
            let deleted = (self.device.now().seconds as u32).max(1);
            let mut inode = self.inode(number)?;
            (inode.links, inode.size, inode.deleted) = (0, 0, deleted);
            self.put_inode(number, &inode)?;
        }
        Ok(tops)
    }

    /// Give them names in /lost+found, which is made if it isn't there.
    fn name_lost(&mut self, work: &mut Work, lost: Vec<u32>) -> Result<()> {
        if lost.is_empty() {
            return Ok(());
        }
        const PLACE: &[u8] = b"lost+found";
        let there = match self.lookup(ROOT, PLACE)? {
            Some(there) if self.inode(there)?.is_dir() => there,
            Some(_) => ROOT,
            None => match self.create(ROOT, PLACE, S_IFDIR | 0o700, 0, (0, 0)) {
                Err(Error::DiskFull) => ROOT,
                result => result?,
            },
        };
        for number in lost {
            let is_dir = self.inode(number)?.is_dir();
            // (It may have been there already, without its entry.)
            let mut name = format!("#{number}");
            while self.lookup(there, name.as_bytes())?.is_some() {
                name.push('+');
            }
            let mode = self.inode(number)?.mode;
            match self.add_entry(there, name.as_bytes(), number, mode) {
                Err(Error::DiskFull) => {
                    self.erase(number, 0)?;
                    continue;
                }
                result => result?,
            }
            self.update(number, |inode| inode.links += 1)?;
            if is_dir {
                let mut inode = self.inode(number)?;
                let block = self.map(number, &mut inode, 0, false)?;
                put32(self.block_mut(block)?, DOT, there);
                self.update(there, |inode| inode.links += 1)?;
            }
            work.done.found += 1;
        }
        Ok(())
    }

    /// The volume is full, up to where a name would go: then what's
    /// nameless has to go, with all that's in it.
    fn erase(&mut self, number: u32, depth: usize) -> Result<()> {
        const DEEPEST: usize = 100;
        if depth < DEEPEST && self.inode(number)?.is_dir() {
            for entry in self.list(number)? {
                if entry.name == b"." || entry.name == b".." {
                    continue;
                }
                let links = self.inode(entry.inode)?.links;
                if links > 1 && !self.inode(entry.inode)?.is_dir() {
                    self.update(entry.inode, |inode| inode.links -= 1)?;
                } else {
                    self.erase(entry.inode, depth + 1)?;
                }
            }
        }
        self.release(number)
    }

    // ---- Writing it down ----

    /// The bitmaps, and how much is free.
    fn write_free(&mut self, work: &mut Work, first_inode: u32) -> Result<()> {
        let (mut free_blocks, mut free_inodes) = (0, 0);
        for group in 0..self.groups {
            let (block_map, inode_map, ..) = self.group(group)?;
            let first = self.first_block(group);
            let mut blocks = vec![0xFF; self.block_size];
            let mut free = 0;
            for bit in (0..self.blocks_per_group.min(self.blocks - first)).filter(|bit| !work.is_used(first + bit)) {
                blocks[bit as usize / 8] &= !(1 << (bit % 8));
                free += 1;
            }
            let mut inodes = vec![0xFF; self.block_size];
            let (mut unused, mut directories) = (0, 0);
            for bit in 0..self.inodes_per_group {
                let number = group * self.inodes_per_group + bit + 1;
                match work.seen.get(&number) {
                    Some(seen) => directories += seen.is_dir as u16,
                    None if number < first_inode => {}
                    None => {
                        inodes[bit as usize / 8] &= !(1 << (bit % 8));
                        unused += 1;
                    }
                }
            }
            for (block, right) in [(block_map, blocks), (inode_map, inodes)] {
                if *self.block(block)? != *right {
                    self.block_mut(block)?.copy_from_slice(&right);
                }
            }
            let (block, at) = self.descriptor(group);
            for (field, right) in [(Self::FREE_BLOCKS.1, free), (Self::FREE_INODES.1, unused), (Self::DIRECTORIES, directories)] {
                if get16(self.block(block)?, at + field) != right {
                    put16(self.block_mut(block)?, at + field, right);
                }
            }
            free_blocks += free as u32;
            free_inodes += unused as u32;
        }
        let (block, at) = self.superblock();
        let sb = self.block_mut(block)?;
        put32(sb, at + Self::FREE_BLOCKS.0, free_blocks);
        put32(sb, at + Self::FREE_INODES.0, free_inodes);
        Ok(())
    }

    /// How many names each file has, and each block of attributes users.
    fn write_counts(&mut self, work: &Work) -> Result<()> {
        for (&number, seen) in &work.seen {
            // A directory has one in its parent, one in itself, and one in
            // each directory in it.
            let own = if number == ROOT { 1 } else { seen.names };
            let links = if seen.is_dir { own + 1 + seen.directories } else { seen.names } as u16;
            let mut inode = self.inode(number)?;
            if inode.links != links {
                inode.links = links;
                self.put_inode(number, &inode)?;
            }
        }
        for (&block, &users) in &work.attributes {
            if get32(self.block(block)?, 4) != users {
                put32(self.block_mut(block)?, 4, users);
            }
        }
        Ok(())
    }

    // ---- What needs new blocks, now that it's known which are free ----

    fn fill_holes(&mut self, work: &mut Work) -> Result<()> {
        for (dir, index) in core::mem::take(&mut work.holes) {
            let mut inode = self.inode(dir)?;
            let block = self.map(dir, &mut inode, index, true);
            self.put_inode(dir, &inode)?;
            let (block, size) = (block?, self.block_size);
            put16(self.new_block(block)?, 4, size as u16);
            if index == 0 {
                // (Whose it is will be put right if it's a lost one.)
                let parent = self.parent_of(work, dir)?;
                self.tidy(block, true, dir, parent)?;
            }
        }
        Ok(())
    }

    /// The directory that has `dir` in it.
    fn parent_of(&mut self, work: &Work, dir: u32) -> Result<u32> {
        let directories: Vec<u32> = work.seen.iter().filter(|(_, seen)| seen.is_dir && seen.directories > 0).map(|(number, _)| *number).collect();
        for parent in directories {
            if self.list(parent)?.iter().any(|entry| entry.inode == dir && entry.name != b"." && entry.name != b"..") {
                return Ok(parent);
            }
        }
        Ok(ROOT)
    }

    fn copy_shared(&mut self, work: &mut Work) -> Result<()> {
        for (number, pointer, from) in core::mem::take(&mut work.copies) {
            let to = match self.allocate_block(from) {
                Ok(to) => to,
                Err(Error::DiskFull) => return Ok(()), // zeros, then
                Err(why) => return Err(why),
            };
            let bytes = self.block(from)?.to_vec();
            self.new_block(to)?.copy_from_slice(&bytes);
            let mut inode = self.inode(number)?;
            inode.sectors += (self.block_size / SECTOR) as u32;
            match pointer {
                Pointer::Inode(place) => inode.block[place] = to,
                Pointer::Block(block, index) => put32(self.block_mut(block)?, index * 4, to),
            }
            self.put_inode(number, &inode)?;
        }
        Ok(())
    }
}

impl Work {
    fn is_used(&self, block: u32) -> bool {
        self.used[block as usize / 8] & 1 << (block % 8) != 0
    }
}

/// Whether a group has a copy of the superblock, when only some do: 0, 1,
/// and the powers of 3, 5 and 7.
fn has_copy(group: u32) -> bool {
    let power = |base: u32| {
        let mut value = base;
        while value < group {
            value = value.saturating_mul(base);
        }
        value == group
    };
    group <= 1 || power(3) || power(5) || power(7)
}
