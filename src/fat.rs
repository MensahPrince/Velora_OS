// ============================================================
// fat.rs
// Reading the volumes that sticks and memory cards come with: FAT12, 16 and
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
// is volume, and what doesn't add up is DeviceFailed. Nothing is written.
//
// This only sees a `Source`, so tests/fat.rs can give it any bytes.
// ============================================================

use crate::error::Error;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

/// Where the volume is.
pub trait Source {
    /// Fill `buffer` from byte `at` on.
    fn read(&self, at: u64, buffer: &mut [u8]) -> Result<(), Error>;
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
/// How much of a directory is read at a time, and of the table.
const PIECE: usize = 32 << 10;
const TABLE_PIECE: usize = 4096;
/// The longest directory that's kept for the next look.
const KEPT_MOST: usize = 256 << 10;
/// In how many pieces a file may be: more than any stick in use has, and
/// what they take in memory is bearable.
const RUNS_MOST: usize = 1 << 16;
/// Clusters are counted from here.
const FIRST: u32 = 2;

pub struct Volume {
    pub kind: Kind,
    /// In bytes: where the table is, where cluster 2 is, and how long each
    /// cluster is.
    table: u64,
    data: u64,
    cluster: u64,
    clusters: u32,
    root: Place,
    /// The directory last looked at.
    kept: Mutex<Option<(Place, Arc<Vec<u8>>)>>,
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
pub fn open(source: &impl Source, size: u64) -> Result<Option<Volume>, Error> {
    let mut sector = [0u8; 512];
    if size < 512 {
        return Ok(None);
    }
    source.read(0, &mut sector)?;
    if sector[510..] != [0x55, 0xAA] {
        return Ok(None);
    }
    let volume = if sector[3..11] == *b"EXFAT   " { exfat(&sector) } else { fat(&sector) };
    // The last cluster has to be there too.
    Ok(volume.filter(|v| v.clusters > 0 && v.table < v.data && v.data + v.clusters as u64 * v.cluster <= size))
}

fn fat(sector: &[u8; 512]) -> Option<Volume> {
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
    Some(Volume {
        kind,
        table: reserved * bytes,
        data: data * bytes,
        cluster: per_cluster * bytes,
        clusters: clusters as u32,
        root,
        kept: Mutex::new(None),
    })
}

fn exfat(sector: &[u8; 512]) -> Option<Volume> {
    let field = |at, length| number(sector, at, length);
    let (sector_bits, cluster_bits) = (field(108, 1), field(109, 1));
    if !(9..=12).contains(&sector_bits) || sector_bits + cluster_bits > 25 {
        return None;
    }
    let table_entries = (field(84, 4) << sector_bits) / 4;
    Some(Volume {
        kind: Kind::ExFat,
        table: field(80, 4) << sector_bits,
        data: field(88, 4) << sector_bits,
        cluster: 1 << (sector_bits + cluster_bits),
        clusters: field(92, 4).min(table_entries.saturating_sub(FIRST as u64)) as u32,
        root: Place::Chain(field(96, 4) as u32),
        kept: Mutex::new(None),
    })
}

/// Where something's clusters are, as far as that has been looked up.
struct Clusters {
    place: Place,
    /// Runs of clusters that follow each other: which one of the file it
    /// begins with, which one of the volume, and how many.
    runs: Vec<(u32, u32, u32)>,
    ended: bool,
    /// The piece of the table last read, and where it's from.
    piece: Vec<u8>,
    piece_at: u64,
}

impl Clusters {
    fn new(place: Place) -> Clusters {
        Clusters { place, runs: Vec::new(), ended: false, piece: Vec::new(), piece_at: 0 }
    }

    /// Where byte `at` is on the volume, and how many follow it there,
    /// having looked no further than for `wanted`. None after the end.
    fn find(&mut self, volume: &Volume, source: &impl Source, at: u64, wanted: u64) -> Result<Option<(u64, u64)>, Error> {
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
        if self.runs.is_empty() {
            volume.check(first)?;
            self.runs.push((0, first, 1));
        }
        while !self.ended {
            let (begin, cluster, count) = self.runs[self.runs.len() - 1];
            if begin + count > until {
                break;
            }
            match self.after(volume, source, cluster + count - 1)? {
                None => self.ended = true,
                // (More than there are: it goes round.)
                Some(_) if begin + count >= volume.clusters => return Err(Error::DeviceFailed),
                Some(next) if next == cluster + count => {
                    let last = self.runs.len() - 1;
                    self.runs[last].2 += 1;
                }
                Some(_) if self.runs.len() >= RUNS_MOST => return Err(Error::DeviceFailed),
                Some(next) => self.runs.push((begin + count, next, 1)),
            }
        }
        let run = self.runs.partition_point(|(begin, ..)| *begin <= index) - 1;
        let (begin, cluster, count) = self.runs[run];
        if index >= begin + count {
            return Ok(None);
        }
        let into = at - begin as u64 * volume.cluster;
        Ok(Some((volume.address(cluster) + into, count as u64 * volume.cluster - into)))
    }

    /// The cluster after `cluster`, as the table says. None if it's the
    /// last.
    fn after(&mut self, volume: &Volume, source: &impl Source, cluster: u32) -> Result<Option<u32>, Error> {
        let n = cluster as u64;
        let (at, length) = match volume.kind {
            Kind::Fat12 => (n * 3 / 2, 2),
            Kind::Fat16 => (n * 2, 2),
            Kind::Fat32 | Kind::ExFat => (n * 4, 4),
        };
        let inside = |piece_at: u64, piece: usize| at >= piece_at && at + length as u64 <= piece_at + piece as u64;
        if !inside(self.piece_at, self.piece.len()) {
            // (FAT12's entries may lie across two pieces: begin with it.)
            let piece = TABLE_PIECE as u64;
            let begin = if volume.kind == Kind::Fat12 { at } else { at / piece * piece };
            // What's after the table is there to be read as well.
            self.piece.resize(TABLE_PIECE.min((volume.data - volume.table - begin) as usize), 0);
            self.piece_at = begin;
            if let Err(why) = source.read(volume.table + begin, &mut self.piece) {
                self.piece.clear();
                return Err(why);
            }
            if !inside(self.piece_at, self.piece.len()) {
                return Err(Error::DeviceFailed);
            }
        }
        let entry = number(&self.piece, (at - self.piece_at) as usize, length) as u32;
        let (next, end) = match volume.kind {
            Kind::Fat12 => (entry >> (n % 2 * 4) as u32 & 0xFFF, 0xFF8),
            Kind::Fat16 => (entry, 0xFFF8),
            Kind::Fat32 => (entry & 0x0FFF_FFFF, 0x0FFF_FFF8),
            Kind::ExFat => (entry, 0xFFFF_FFF8),
        };
        if next >= end {
            return Ok(None);
        }
        volume.check(next)?;
        Ok(Some(next))
    }
}

/// An open file.
pub struct File {
    pub item: Item,
    clusters: Clusters,
}

impl File {
    pub fn new(item: Item) -> File {
        File { item, clusters: Clusters::new(item.place) }
    }

    /// Read from byte `at` on. Fewer at its end, and 0 there.
    pub fn read(&mut self, volume: &Volume, source: &impl Source, at: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        let total = self.item.size.saturating_sub(at).min(buffer.len() as u64) as usize;
        // What has never been written isn't on the volume.
        let written = self.item.written.saturating_sub(at).min(total as u64) as usize;
        buffer[written..total].fill(0);
        let mut done = 0;
        while done < written {
            let at = at + done as u64;
            let left = written - done;
            // (The table says it ends sooner than the directory does.)
            let (from, there) = self.clusters.find(volume, source, at, left as u64)?.ok_or(Error::DeviceFailed)?;
            let count = there.min(left as u64) as usize;
            source.read(from, &mut buffer[done..done + count])?;
            done += count;
        }
        Ok(total)
    }
}

impl Volume {
    fn check(&self, cluster: u32) -> Result<(), Error> {
        if (FIRST..self.clusters + FIRST).contains(&cluster) { Ok(()) } else { Err(Error::DeviceFailed) }
    }

    fn address(&self, cluster: u32) -> u64 {
        self.data + (cluster - FIRST) as u64 * self.cluster
    }

    pub fn root(&self) -> Item {
        Item { is_dir: true, size: 0, modified: 0, place: self.root, written: 0 }
    }

    /// A directory's bytes, up to its end.
    fn directory(&self, source: &impl Source, item: &Item) -> Result<Arc<Vec<u8>>, Error> {
        if !item.is_dir {
            return Err(Error::NotADirectory);
        }
        if let Some((place, bytes)) = &*self.kept.lock()
            && *place == item.place
        {
            return Ok(bytes.clone());
        }
        let mut clusters = Clusters::new(item.place);
        let mut bytes = Vec::new();
        while let Some((from, there)) = clusters.find(self, source, bytes.len() as u64, 1)? {
            if bytes.len() >= DIRECTORY_MOST {
                return Err(Error::DeviceFailed);
            }
            let (begin, count) = (bytes.len(), there.min(PIECE as u64) as usize);
            bytes.resize(begin + count, 0);
            source.read(from, &mut bytes[begin..])?;
            // An entry that begins with 0 is after the last one.
            if let Some(end) = bytes[begin..].chunks(ENTRY).position(|entry| entry[0] == 0) {
                bytes.truncate(begin + end * ENTRY);
                break;
            }
        }
        let bytes = Arc::new(bytes);
        if bytes.len() <= KEPT_MOST {
            let before = self.kept.lock().replace((item.place, bytes.clone()));
            drop(before);
        }
        Ok(bytes)
    }

    /// Everything in a directory, until `visit` returns false.
    pub fn list(&self, source: &impl Source, directory: &Item, mut visit: impl FnMut(&str, &Item) -> bool) -> Result<(), Error> {
        let bytes = self.directory(source, directory)?;
        let mut visit = |name: &str, item: &Item| {
            // Names that couldn't be a part of a path, if somebody made some.
            name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) || visit(name, item)
        };
        if self.kind == Kind::ExFat { exfat_entries(&bytes, &mut visit) } else { fat_entries(&bytes, self.kind, &mut visit) }
        Ok(())
    }

    /// What's at `path`, from the root on, whatever its capitals. NotFound
    /// if there's nothing.
    pub fn find<'a>(&self, source: &impl Source, path: impl Iterator<Item = &'a str>) -> Result<Item, Error> {
        let mut at = self.root();
        for part in path {
            let mut found = None;
            self.list(source, &at, |name, item| {
                if same(name, part) {
                    found = Some(*item);
                }
                found.is_none()
            })?;
            at = found.ok_or(Error::NotFound)?;
        }
        Ok(at)
    }
}

fn same(a: &str, b: &str) -> bool {
    a == b || a.chars().flat_map(char::to_uppercase).eq(b.chars().flat_map(char::to_uppercase))
}

const IS_VOLUME_NAME: u8 = 0x08;
const IS_DIRECTORY: u8 = 0x10;
const IS_LONG_NAME: u8 = 0x0F;

fn fat_entries(bytes: &[u8], kind: Kind, visit: &mut dyn FnMut(&str, &Item) -> bool) {
    // The long name's pieces come before the entry, the last one first:
    // what there is so far, which piece is next, and what they say of the
    // short name.
    let (mut long, mut next, mut sum) = ([0u16; 20 * 13], 0usize, 0u8);
    let mut pieces = 0;
    for entry in bytes.chunks_exact(ENTRY) {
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
        if !visit(&name, &item) {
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

fn exfat_entries(bytes: &[u8], visit: &mut dyn FnMut(&str, &Item) -> bool) {
    const FILE: u8 = 0x85;
    const STREAM: u8 = 0xC0;
    const NAME: u8 = 0xC1;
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
        if !visit(&wide(&units), &item) {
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

/// (For tests: a volume in memory.)
impl Source for Vec<u8> {
    fn read(&self, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let at = usize::try_from(at).map_err(|_| Error::DeviceFailed)?;
        let end = at.checked_add(buffer.len()).ok_or(Error::DeviceFailed)?;
        buffer.copy_from_slice(self.get(at..end).ok_or(Error::DeviceFailed)?);
        Ok(())
    }
}
