// ============================================================
// fat.rs
// The volumes that sticks and memory cards come with: FAT12, 16 and
// 32 (Microsoft's "FAT32 File System Specification", 1.03) and exFAT (its
// "exFAT file system specification").
//
// All of them divide the space into clusters. A table (the FAT) says for
// each cluster which one comes after it in its file. A directory is a file
// of entries of 32 bytes: with FAT one for each file, after others with its
// long name in pieces; with exFAT a set of them for each file.
//
// The volume may be damaged, or made by somebody to do damage. So every
// number is checked before it's used, nothing goes on for longer than there
// is volume, and what doesn't add up is DeviceFailed.
//
//   fat.rs          how a volume is laid out, and reading it
//   fat/cache.rs    what's been read of its tables and directories, and
//                   what's still to be written
//   fat/change.rs   making, writing, renaming and removing
//   fat/entries.rs  a directory's entries, for writing them
//
// This only sees a `Source`, so tests/fat.rs can give it any bytes. Whoever
// has the volume has it alone: src/usb/files.rs sees to that.
// ============================================================

mod cache;
mod change;
mod entries;

use crate::error::Error;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use cache::Cache;
use core::ops::Range;

pub use change::Usage;

/// Where the volume is.
pub trait Source {
    /// Fill `buffer` from byte `at` on.
    fn read(&self, at: u64, buffer: &mut [u8]) -> Result<(), Error>;
    /// Write all of `data` from byte `at` on.
    fn write(&self, at: u64, data: &[u8]) -> Result<(), Error>;
    /// Have what's been written stored for good.
    fn flush(&self) -> Result<(), Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Fat12,
    Fat16,
    Fat32,
    ExFat,
}

/// The most of a directory that's read. FAT's can't be longer.
const DIRECTORY_MOST: usize = 2 << 20;
const ENTRY: usize = 32;
/// How much of a directory is read at a time.
const PIECE: usize = 32 << 10;
/// In how many pieces a file may be: more than any stick in use has, and
/// what they take in memory is bearable.
const RUNS_MOST: usize = 1 << 16;
/// Clusters are counted from here.
const FIRST: u32 = 2;

/// How a volume is laid out.
#[derive(Clone, Copy)]
struct Layout {
    kind: Kind,
    /// In bytes: where the table is, how long it is, where cluster 2 is, and
    /// how long each cluster is.
    table: u64,
    table_length: u64,
    data: u64,
    cluster: u64,
    clusters: u32,
    /// How many copies of the table are kept, one after the other.
    tables: u64,
    root: Place,
    /// Where the count of free clusters is kept, if it is. (FAT32)
    counts: Option<u64>,
}

pub struct Volume<S> {
    pub kind: Kind,
    layout: Layout,
    disk: Cache<S>,
    /// The open files, by numbers of their own.
    open: BTreeMap<u32, Open>,
    next: u32,
    /// What's needed to change it, once something has been.
    changes: Option<change::Changes>,
}

/// An open file, whoever has it open.
struct Open {
    item: Item,
    clusters: Clusters,
    /// Where its entries are. None once it's been removed.
    entries: Option<Vec<u64>>,
    users: u32,
    /// Its entries don't say yet how it is now.
    changed: bool,
}

/// Where something's bytes are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// From this cluster on, as the table says.
    Chain(u32),
    /// One after another from this cluster on, for so many bytes. The table
    /// isn't asked. (exFAT)
    Row(u32, u64),
    /// Not in clusters: the root directory of FAT12 and 16.
    Fixed(u64, u64),
}

/// What was found, and where.
#[derive(Clone, Debug)]
pub struct Found {
    pub item: Item,
    /// Where on the volume its entries are, in order. None for the root.
    entries: Vec<u64>,
    /// The directories that lead to it, from the root on.
    way: Vec<Place>,
}

/// A file or directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item {
    pub is_dir: bool,
    pub size: u64,
    /// When it was last changed, in seconds since 1970.
    pub modified: i64,
    place: Place,
    /// So much of it has been written. The rest reads as zeros. (exFAT)
    written: u64,
}

fn number(bytes: &[u8], at: usize, length: usize) -> u64 {
    bytes[at..at + length].iter().rev().fold(0, |value, byte| value << 8 | *byte as u64)
}

/// See what's in `source`, of `size` bytes. None if it's no such volume.
pub fn open<S: Source>(source: S, size: u64) -> Result<Option<Volume<S>>, Error> {
    let mut sector = [0u8; 512];
    if size < 512 {
        return Ok(None);
    }
    source.read(0, &mut sector)?;
    if sector[510..] != [0x55, 0xAA] {
        return Ok(None);
    }
    let layout = if sector[3..11] == *b"EXFAT   " { exfat(&sector) } else { fat(&sector) };
    // The last cluster has to be there too.
    let fits = |l: &Layout| l.clusters > 0 && l.table + l.tables * l.table_length <= l.data && l.data + l.clusters as u64 * l.cluster <= size;
    let volume = |layout: Layout| Volume { kind: layout.kind, layout, disk: Cache::new(source, size), open: BTreeMap::new(), next: 0, changes: None };
    Ok(layout.filter(fits).map(volume))
}

fn fat(sector: &[u8; 512]) -> Option<Layout> {
    let field = |at, length| number(sector, at, length);
    let (bytes, per_cluster, reserved, tables, entries) = (field(11, 2), field(13, 1), field(14, 2), field(16, 1), field(17, 2));
    let right = matches!(sector[0], 0xEB | 0xE9)
        && matches!(bytes, 512 | 1024 | 2048 | 4096)
        && per_cluster.is_power_of_two()
        && reserved != 0
        && matches!(tables, 1 | 2)
        && matches!(sector[21], 0xF0 | 0xF8..);
    if !right {
        return None;
    }
    let either = |short, long| if short != 0 { short } else { long };
    let (sectors, table) = (either(field(19, 2), field(32, 4)), either(field(22, 2), field(36, 4)));
    let root_at = reserved + tables * table;
    let data = root_at + (entries * ENTRY as u64).div_ceil(bytes);
    let clusters = sectors.checked_sub(data)? / per_cluster;
    let kind = match clusters {
        _ if field(22, 2) == 0 => Kind::Fat32,
        ..4085 => Kind::Fat12,
        _ => Kind::Fat16,
    };
    let bits = match kind {
        Kind::Fat12 => 12,
        Kind::Fat16 => 16,
        _ => 32,
    };
    // No more than the table has entries for.
    let clusters = clusters.min((table * bytes * 8 / bits).saturating_sub(FIRST as u64)).min(0x0FFF_FFF5);
    let root = if kind == Kind::Fat32 { Place::Chain(field(44, 4) as u32) } else { Place::Fixed(root_at * bytes, entries * ENTRY as u64) };
    // Usually all copies are kept the same. FAT32 can say that only one is.
    let flags = if kind == Kind::Fat32 { field(40, 2) } else { 0 };
    let (tables, used) = if flags & 0x80 != 0 { (1, (flags & 0xF).min(tables - 1)) } else { (tables, 0) };
    let counts = Some(field(48, 2)).filter(|at| kind == Kind::Fat32 && *at != 0 && *at < reserved);
    Some(Layout {
        kind,
        table: (reserved + used * table) * bytes,
        table_length: table * bytes,
        tables,
        counts: counts.map(|at| at * bytes),
        data: data * bytes,
        cluster: per_cluster * bytes,
        clusters: clusters as u32,
        root,
    })
}

fn exfat(sector: &[u8; 512]) -> Option<Layout> {
    let field = |at, length| number(sector, at, length);
    let (sector_bits, cluster_bits) = (field(108, 1), field(109, 1));
    if !(9..=12).contains(&sector_bits) || sector_bits + cluster_bits > 25 {
        return None;
    }
    let table_entries = (field(84, 4) << sector_bits) / 4;
    Some(Layout {
        kind: Kind::ExFat,
        table: field(80, 4) << sector_bits,
        table_length: field(84, 4) << sector_bits,
        tables: 1,
        counts: None,
        data: field(88, 4) << sector_bits,
        cluster: 1 << (sector_bits + cluster_bits),
        clusters: field(92, 4).min(table_entries.saturating_sub(FIRST as u64)) as u32,
        root: Place::Chain(field(96, 4) as u32),
    })
}

/// Where something's clusters are, as far as that has been looked up.
struct Clusters {
    place: Place,
    /// Runs of clusters that follow each other: which one of the file it
    /// begins with, which one of the volume, and how many.
    runs: Vec<(u32, u32, u32)>,
    ended: bool,
}

impl Clusters {
    fn new(place: Place) -> Clusters {
        Clusters { place, runs: Vec::new(), ended: false }
    }

    /// Where byte `at` is on the volume, and how many follow it there,
    /// having looked no further than for `wanted`. None after the end.
    fn find<S: Source>(&mut self, volume: &Layout, disk: &mut Cache<S>, at: u64, wanted: u64) -> Result<Option<(u64, u64)>, Error> {
        let first = match self.place {
            Place::Fixed(start, length) => return Ok((at < length).then(|| (start + at, length - at))),
            Place::Row(first, length) => {
                if at >= length {
                    return Ok(None);
                }
                let last = first as u64 + (length - 1) / volume.cluster;
                volume.check(first)?;
                volume.check(u32::try_from(last).map_err(|_| Error::DeviceFailed)?)?;
                return Ok(Some((volume.address(first) + at, length - at)));
            }
            Place::Chain(first) => first,
        };
        let index = u32::try_from(at / volume.cluster).map_err(|_| Error::DeviceFailed)?;
        let until = u32::try_from((at + wanted.max(1) - 1) / volume.cluster).map_err(|_| Error::DeviceFailed)?;
        self.walk(volume, disk, first, until)?;
        let run = self.runs.partition_point(|(begin, ..)| *begin <= index) - 1;
        let (begin, cluster, count) = self.runs[run];
        if index >= begin + count {
            return Ok(None);
        }
        let into = at - begin as u64 * volume.cluster;
        Ok(Some((volume.address(cluster) + into, count as u64 * volume.cluster - into)))
    }

    /// Look up the runs of a chain that begins with `first`, up to cluster
    /// `until` of the file.
    fn walk<S: Source>(&mut self, volume: &Layout, disk: &mut Cache<S>, first: u32, until: u32) -> Result<(), Error> {
        if self.runs.is_empty() {
            volume.check(first)?;
            self.runs.push((0, first, 1));
        }
        while !self.ended {
            let (begin, cluster, count) = self.runs[self.runs.len() - 1];
            if begin + count > until {
                break;
            }
            match volume.after(disk, cluster + count - 1)? {
                None => self.ended = true,
                // (More than there are: it goes round.)
                Some(_) if begin + count >= volume.clusters => return Err(Error::DeviceFailed),
                Some(next) => self.add(begin + count, next, 1)?,
            }
        }
        Ok(())
    }

    /// `count` clusters from `cluster` on come next, as number `begin` of
    /// the file and on.
    fn add(&mut self, begin: u32, cluster: u32, count: u32) -> Result<(), Error> {
        let full = self.runs.len() >= RUNS_MOST;
        match self.runs.last_mut() {
            Some(last) if last.1 + last.2 == cluster => last.2 += count,
            _ if full => return Err(Error::DeviceFailed),
            _ => self.runs.push((begin, cluster, count)),
        }
        Ok(())
    }
}

impl Layout {
    /// Where cluster `n`'s entry in the table is, and how long.
    fn entry(&self, n: u32) -> (u64, usize) {
        let n = n as u64;
        match self.kind {
            Kind::Fat12 => (self.table + n * 3 / 2, 2),
            Kind::Fat16 => (self.table + n * 2, 2),
            Kind::Fat32 | Kind::ExFat => (self.table + n * 4, 4),
        }
    }

    /// The cluster after `cluster`, as the table says. None if it's the
    /// last.
    fn after<S: Source>(&self, disk: &mut Cache<S>, cluster: u32) -> Result<Option<u32>, Error> {
        let (at, length) = self.entry(cluster);
        let mut entry = [0u8; 4];
        disk.read(at, &mut entry[..length])?;
        let entry = u32::from_le_bytes(entry);
        let (next, end) = match self.kind {
            Kind::Fat12 => (entry >> (cluster % 2 * 4) & 0xFFF, 0xFF8),
            Kind::Fat16 => (entry, 0xFFF8),
            Kind::Fat32 => (entry & 0x0FFF_FFFF, 0x0FFF_FFF8),
            Kind::ExFat => (entry, 0xFFFF_FFF8),
        };
        if next >= end {
            return Ok(None);
        }
        self.check(next)?;
        Ok(Some(next))
    }

    fn check(&self, cluster: u32) -> Result<(), Error> {
        if (FIRST..self.clusters + FIRST).contains(&cluster) { Ok(()) } else { Err(Error::DeviceFailed) }
    }

    fn address(&self, cluster: u32) -> u64 {
        self.data + (cluster - FIRST) as u64 * self.cluster
    }
}

impl<S: Source> Volume<S> {
    pub fn root(&self) -> Item {
        Item { is_dir: true, size: 0, modified: 0, place: self.layout.root, written: 0 }
    }

    /// Have a file open. It has to be closed again.
    pub fn open(&mut self, found: &Found) -> u32 {
        let known = self.known(&found.entries);
        if let Some(open) = known.and_then(|number| self.open.get_mut(&number)) {
            open.users += 1;
            return known.unwrap();
        }
        while self.open.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1);
        }
        let item = found.item;
        self.open.insert(self.next, Open { item, clusters: Clusters::new(item.place), entries: Some(found.entries.clone()), users: 1, changed: false });
        self.next
    }

    /// The number of the open file with these entries.
    fn known(&self, entries: &[u64]) -> Option<u32> {
        self.open.iter().find(|(_, open)| open.entries.as_deref() == Some(entries)).map(|(number, _)| *number)
    }

    /// An open file, as it is now.
    pub fn item(&self, number: u32) -> Result<Item, Error> {
        self.open.get(&number).map(|open| open.item).ok_or(Error::NotOpen)
    }

    /// Read an open file from byte `at` on. Fewer at its end, and 0 there.
    pub fn read(&mut self, number: u32, at: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        let open = self.open.get_mut(&number).ok_or(Error::NotOpen)?;
        let total = open.item.size.saturating_sub(at).min(buffer.len() as u64) as usize;
        // What has never been written isn't on the volume.
        let written = open.item.written.saturating_sub(at).min(total as u64) as usize;
        buffer[written..total].fill(0);
        let mut done = 0;
        while done < written {
            let at = at + done as u64;
            let left = written - done;
            // (The table says it ends sooner than the directory does.)
            let (from, there) = open.clusters.find(&self.layout, &mut self.disk, at, left as u64)?.ok_or(Error::DeviceFailed)?;
            let count = there.min(left as u64) as usize;
            self.disk.read_data(from, &mut buffer[done..done + count])?;
            done += count;
        }
        Ok(total)
    }

    /// A directory's bytes, up to its end.
    fn directory(&mut self, item: &Item) -> Result<Vec<u8>, Error> {
        if !item.is_dir {
            return Err(Error::NotADirectory);
        }
        let mut clusters = Clusters::new(item.place);
        let mut bytes = Vec::new();
        while let Some((from, there)) = clusters.find(&self.layout, &mut self.disk, bytes.len() as u64, 1)? {
            if bytes.len() >= DIRECTORY_MOST {
                return Err(Error::DeviceFailed);
            }
            let (begin, count) = (bytes.len(), there.min(PIECE as u64) as usize);
            bytes.resize(begin + count, 0);
            self.disk.read(from, &mut bytes[begin..])?;
            // An entry that begins with 0 is after the last one.
            if let Some(end) = bytes[begin..].chunks(ENTRY).position(|entry| entry[0] == 0) {
                bytes.truncate(begin + end * ENTRY);
                break;
            }
        }
        Ok(bytes)
    }

    /// Everything in a directory, until `visit` returns false.
    pub fn list(&mut self, directory: &Item, mut visit: impl FnMut(&str, &Item) -> bool) -> Result<(), Error> {
        self.scan(directory, |name, item, _| visit(name, item))
    }

    /// The same, and which of the directory's entries are its.
    fn scan(&mut self, directory: &Item, mut visit: impl FnMut(&str, &Item, Range<usize>) -> bool) -> Result<(), Error> {
        let bytes = self.directory(directory)?;
        let mut visit = |name: &str, item: &Item, entries: Range<usize>| {
            // Names that couldn't be a part of a path, if somebody made some.
            name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) || visit(name, item, entries)
        };
        if self.kind == Kind::ExFat { exfat_entries(&bytes, &mut visit) } else { fat_entries(&bytes, self.kind, &mut visit) }
        Ok(())
    }

    /// What's at `path`, from the root on, whatever its capitals. NotFound
    /// if there's nothing.
    pub fn find<'a>(&mut self, path: impl Iterator<Item = &'a str>) -> Result<Found, Error> {
        let mut at = Found { item: self.root(), entries: Vec::new(), way: Vec::new() };
        for part in path {
            at = self.find_in(&at, part)?;
        }
        Ok(at)
    }

    /// What's called `name` in a directory.
    pub fn find_in(&mut self, directory: &Found, name: &str) -> Result<Found, Error> {
        let mut found = None;
        self.scan(&directory.item, |other, item, entries| {
            if same(other, name) {
                found = Some((*item, entries));
            }
            found.is_none()
        })?;
        let (mut item, range) = found.ok_or(Error::NotFound)?;
        let entries = self.addresses(directory.item.place, range)?;
        // If it's open, that says better how it is.
        if let Some(open) = self.known(&entries).and_then(|number| self.open.get(&number)) {
            item = open.item;
        }
        let way = directory.way.iter().copied().chain([directory.item.place]).collect();
        Ok(Found { item, entries, way })
    }

    /// Where a directory's entries with these numbers are.
    fn addresses(&mut self, directory: Place, range: Range<usize>) -> Result<Vec<u64>, Error> {
        let mut clusters = Clusters::new(directory);
        let mut address = |index: usize| {
            let found = clusters.find(&self.layout, &mut self.disk, (index * ENTRY) as u64, 1)?;
            found.map(|(at, _)| at).ok_or(Error::DeviceFailed)
        };
        range.map(&mut address).collect()
    }
}

fn same(a: &str, b: &str) -> bool {
    a == b || a.chars().flat_map(char::to_uppercase).eq(b.chars().flat_map(char::to_uppercase))
}

const IS_VOLUME_NAME: u8 = 0x08;
const IS_DIRECTORY: u8 = 0x10;
const IS_LONG_NAME: u8 = 0x0F;

fn fat_entries(bytes: &[u8], kind: Kind, visit: &mut dyn FnMut(&str, &Item, Range<usize>) -> bool) {
    // The long name's pieces come before the entry, the last one first:
    // what there is so far, which piece is next, and what they say of the
    // short name.
    let (mut long, mut next, mut sum) = ([0u16; 20 * 13], 0usize, 0u8);
    let mut pieces = 0;
    for (index, entry) in bytes.chunks_exact(ENTRY).enumerate() {
        const DELETED: u8 = 0xE5;
        if entry[0] == DELETED {
            pieces = 0;
            continue;
        }
        if entry[11] & 0x3F == IS_LONG_NAME {
            let piece = (entry[0] & 0x1F) as usize;
            if entry[0] & 0x40 != 0 && (1..=20).contains(&piece) {
                (pieces, next, sum) = (piece, piece, entry[13]);
                long.fill(0);
            }
            if pieces == 0 || piece != next || entry[13] != sum || piece == 0 {
                pieces = 0;
                continue;
            }
            for (i, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().enumerate() {
                long[(piece - 1) * 13 + i] = number(entry, at, 2) as u16;
            }
            next -= 1;
            continue;
        }
        let has_long = pieces != 0 && next == 0 && entry[..11].iter().fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte)) == sum;
        let units = if has_long { &long[..pieces * 13] } else { &[] };
        let first = if has_long { index - pieces } else { index };
        pieces = 0;
        if entry[11] & IS_VOLUME_NAME != 0 {
            continue;
        }
        let name = if has_long { wide(units) } else { short_name(entry) };
        let is_dir = entry[11] & IS_DIRECTORY != 0;
        let high = if kind == Kind::Fat32 { number(entry, 20, 2) as u32 & 0x0FFF } else { 0 };
        let size = if is_dir { 0 } else { number(entry, 28, 4) };
        let place = Place::Chain(high << 16 | number(entry, 26, 2) as u32);
        let item = Item { is_dir, size, modified: time(number(entry, 24, 2), number(entry, 22, 2)), place, written: size };
        if !visit(&name, &item, first..index + 1) {
            return;
        }
    }
}

/// Up to its end, if it has one.
fn wide(units: &[u16]) -> String {
    let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
    char::decode_utf16(units[..end].iter().copied()).map(|c| c.unwrap_or('_')).collect()
}

/// 8 letters, and 3 after the dot. Which alphabet those above 0x7F are from
/// isn't said, but what has such a letter has a long name nearly always.
fn short_name(entry: &[u8]) -> String {
    let part = |bytes: &[u8], small: bool| -> String {
        let end = bytes.iter().rposition(|byte| *byte != b' ').map_or(0, |last| last + 1);
        let letter = |byte: &u8| match *byte {
            0x80.. => '_',
            byte if small => byte.to_ascii_lowercase() as char,
            byte => byte as char,
        };
        bytes[..end].iter().map(letter).collect()
    };
    let mut name = part(&entry[..8], entry[12] & 0x08 != 0);
    let after = part(&entry[8..11], entry[12] & 0x10 != 0);
    if !after.is_empty() {
        name.push('.');
        name += &after;
    }
    name
}

/// Kinds of exFAT's entries.
const FILE: u8 = 0x85;
const STREAM: u8 = 0xC0;
const NAME: u8 = 0xC1;

fn exfat_entries(bytes: &[u8], visit: &mut dyn FnMut(&str, &Item, Range<usize>) -> bool) {
    let entries: Vec<&[u8]> = bytes.chunks_exact(ENTRY).collect();
    for (index, entry) in entries.iter().enumerate() {
        if entry[0] != FILE {
            continue;
        }
        let Some([stream, names @ ..]) = entries.get(index + 1..index + 1 + entry[1] as usize) else { continue };
        if stream[0] != STREAM {
            continue;
        }
        let length = stream[3] as usize;
        let units: Vec<u16> = names
            .iter()
            .take_while(|name| name[0] == NAME)
            .flat_map(|name| (2..ENTRY).step_by(2).map(|at| number(name, at, 2) as u16))
            .take(length)
            .collect();
        if units.len() < length {
            continue; // a piece of its name is missing
        }
        let is_dir = entry[4] & IS_DIRECTORY != 0;
        let (written, first, size) = (number(stream, 8, 8), number(stream, 20, 4) as u32, number(stream, 24, 8));
        let in_a_row = stream[1] & 0b10 != 0;
        let mut modified = time(number(entry, 14, 2), number(entry, 12, 2));
        // How far that is from UTC, in quarters of an hour, if it's known.
        if modified != 0 && entry[23] & 0x80 != 0 {
            let quarters = ((entry[23] << 1) as i8 >> 1) as i64;
            modified -= quarters * 15 * 60;
        }
        // An empty directory has no clusters at all.
        let place = if in_a_row || size == 0 { Place::Row(first, size) } else { Place::Chain(first) };
        let item = Item { is_dir, size: if is_dir { 0 } else { size }, modified, place, written: written.min(size) };
        if !visit(&wide(&units), &item, index..index + 1 + entry[1] as usize) {
            return;
        }
    }
}

/// Seconds since 1970, from a date and time as DOS had them. 0 if there's
/// none.
fn time(date: u64, time: u64) -> i64 {
    let (year, month, day) = (1980 + (date >> 9) as i64, (date >> 5 & 0xF) as i64, (date & 0x1F) as i64);
    if !(1..=12).contains(&month) || day == 0 {
        return 0;
    }
    // Years that begin in March have their odd day at the end.
    let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (m * 153 + 2) / 5 + day - 1 - 719_468;
    days * 86400 + (time >> 11) as i64 * 3600 + (time >> 5 & 0x3F) as i64 * 60 + (time & 0x1F) as i64 * 2
}
