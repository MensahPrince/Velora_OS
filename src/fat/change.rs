// ============================================================
// fat/change.rs
// Changing a volume: making, writing, renaming and removing.
//
// Before the first change the volume is marked as being in use, and once
// everything is written, that's taken back: a system that finds the mark
// knows that the stick was pulled out too soon, and offers to look for
// damage. Which clusters are free is looked up once, and then known.
// ============================================================

use super::cache::LARGE;
use super::entries::{self, Entry, Short};
use super::{number, Clusters, Found, Item, Kind, Place, Source, Volume, ENTRY, FIRST, IS_DIRECTORY, IS_LONG_NAME, IS_VOLUME_NAME};
use crate::error::Error;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::ops::Range;

/// The longest file that FAT can have.
const FAT_LONGEST: u64 = u32::MAX as u64;
/// The most of a directory: 65536 entries with FAT, more than anybody has
/// with exFAT.
const DIRECTORY_LONGEST: u64 = 2 << 20;
/// Volumes with more clusters aren't written to: knowing which are free
/// would take more than 8 MiB.
const CLUSTERS_MOST: u32 = 1 << 26;
/// With so many sectors to be written, they're written.
const CHANGED_MOST: usize = 2048;

/// What's needed to change a volume.
pub struct Changes {
    /// A bit for each cluster that's used.
    used: Vec<u8>,
    free: u32,
    /// Where to look for the next free one.
    hint: u32,
    /// Where exFAT keeps the same bits, and which letters are capitals of
    /// which.
    bitmap: Clusters,
    capitals: Vec<u16>,
    /// It was marked as in use when we came.
    was_marked: bool,
    marked: bool,
    /// Writing failed, and nobody has been told yet.
    trouble: Option<Error>,
}

/// For `df`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub cluster: u64,
    pub clusters: u64,
    pub free: u64,
}

/// What a cluster's entry in the table is to say.
#[derive(Clone, Copy)]
enum Next {
    Free,
    End,
    To(u32),
}

impl Clusters {
    /// How many there are, having looked at all.
    fn count<S: Source>(&mut self, volume: &mut Volume<S>) -> Result<u32, Error> {
        match self.place {
            Place::Fixed(..) => Err(Error::DiskFull),
            Place::Row(first, length) => {
                let count = u32::try_from(length.div_ceil(volume.layout.cluster)).map_err(|_| Error::DeviceFailed)?;
                if count > 0 {
                    volume.layout.check(first)?;
                    volume.layout.check(first.checked_add(count - 1).ok_or(Error::DeviceFailed)?)?;
                }
                Ok(count)
            }
            Place::Chain(0) => Ok(0),
            Place::Chain(first) => {
                self.walk(&volume.layout, &mut volume.disk, first, u32::MAX)?;
                Ok(self.runs.last().map_or(0, |(begin, _, count)| begin + count))
            }
        }
    }

    /// Number `index` of them, which has to be there.
    fn cluster(&self, index: u32) -> u32 {
        match self.place {
            Place::Row(first, _) => first + index,
            _ => {
                let (begin, cluster, _) = self.runs[self.runs.partition_point(|(begin, ..)| *begin <= index) - 1];
                cluster + index - begin
            }
        }
    }
}

impl<S: Source> Volume<S> {
    fn changes(&mut self) -> Result<&mut Changes, Error> {
        self.changes.as_mut().ok_or(Error::DeviceFailed)
    }

    /// Before anything is changed.
    fn begin(&mut self) -> Result<(), Error> {
        self.look()?;
        if self.disk.changed() > CHANGED_MOST {
            self.flush()?;
        }
        let changes = self.changes()?;
        if let Some(why) = changes.trouble.take() {
            return Err(why);
        }
        if !changes.marked {
            self.mark(true)?;
            self.changes()?.marked = true;
        }
        Ok(())
    }

    /// Say in the first sector whether it's in use. (Nothing else keeps
    /// that sector, so it's read each time.)
    fn mark(&mut self, on: bool) -> Result<bool, Error> {
        let (at, bit) = match self.kind {
            Kind::ExFat => (106, 2),
            Kind::Fat32 => (65, 1),
            _ => (37, 1),
        };
        let mut sector = [0; 512];
        self.disk.source().read(0, &mut sector)?;
        let was = sector[at] & bit != 0;
        sector[at] = if on { sector[at] | bit } else { sector[at] & !bit };
        self.disk.source().write(0, &sector)?;
        Ok(was)
    }

    /// Find out what's free, if that's not known yet.
    fn look(&mut self) -> Result<(), Error> {
        if self.changes.is_some() {
            return Ok(());
        }
        let clusters = self.layout.clusters;
        if clusters > CLUSTERS_MOST {
            return Err(Error::ReadOnly);
        }
        let mut sector = [0; 512];
        self.disk.source().read(0, &mut sector)?;
        let was_marked = match self.kind {
            Kind::ExFat => sector[106] & 2 != 0,
            Kind::Fat32 => sector[65] & 1 != 0,
            _ => sector[37] & 1 != 0,
        };
        let mut used = alloc::vec![0u8; clusters.div_ceil(8) as usize];
        let (mut bitmap, mut capitals) = (Clusters::new(Place::Chain(0)), Vec::new());
        if self.kind == Kind::ExFat {
            // (With two tables, both would have to be kept up. Nobody does.)
            if sector[110] != 1 {
                return Err(Error::ReadOnly);
            }
            let root = self.directory(&self.root())?;
            let find = |kind: u8| root.chunks_exact(ENTRY).find(|entry| entry[0] == kind).map(|entry| (number(entry, 20, 4) as u32, number(entry, 24, 8)));
            let (Some((bits, bits_length)), Some((letters, letters_length))) = (find(0x81), find(0x82)) else { return Err(Error::ReadOnly) };
            if bits_length < used.len() as u64 || !(2..=128 << 10).contains(&letters_length) {
                return Err(Error::DeviceFailed);
            }
            bitmap = Clusters::new(Place::Chain(bits));
            self.read_all(&mut bitmap, &mut used)?;
            let mut table = alloc::vec![0; letters_length as usize / 2 * 2];
            self.read_all(&mut Clusters::new(Place::Chain(letters)), &mut table)?;
            capitals = capital_letters(&table);
        } else {
            self.read_table(&mut used)?;
        }
        // What's past the end isn't there.
        let extra = clusters % 8;
        if extra != 0 {
            *used.last_mut().ok_or(Error::DeviceFailed)? |= 0xFF << extra;
        }
        let free = used.iter().map(|byte| byte.count_zeros()).sum();
        self.changes = Some(Changes { used, free, hint: 0, bitmap, capitals, was_marked, marked: false, trouble: None });
        Ok(())
    }

    fn read_all(&mut self, clusters: &mut Clusters, buffer: &mut [u8]) -> Result<(), Error> {
        let mut done = 0;
        while done < buffer.len() {
            let left = buffer.len() - done;
            let (at, there) = clusters.find(&self.layout, &mut self.disk, done as u64, left as u64)?.ok_or(Error::DeviceFailed)?;
            let count = left.min(there.min(LARGE as u64) as usize);
            self.disk.read_past(at, &mut buffer[done..done + count])?;
            done += count;
        }
        Ok(())
    }

    /// Which clusters FAT's table says are used.
    fn read_table(&mut self, used: &mut [u8]) -> Result<(), Error> {
        let last = self.layout.clusters + FIRST;
        // (Pieces that hold whole entries, FAT12's too.)
        let each = match self.kind {
            Kind::Fat12 => 32 << 10,
            Kind::Fat16 => LARGE as u32 / 2,
            _ => LARGE as u32 / 4,
        };
        let mut piece = Vec::new();
        for begin in (0..last).step_by(each as usize) {
            let end = last.min(begin + each);
            let at = self.layout.entry(begin).0;
            let (until, length) = self.layout.entry(end - 1);
            piece.resize((until + length as u64 - at) as usize, 0);
            self.disk.read_past(at, &mut piece)?;
            for n in begin.max(FIRST)..end {
                let (from, length) = self.layout.entry(n);
                let entry = number(&piece, (from - at) as usize, length) as u32;
                let entry = match self.kind {
                    Kind::Fat12 => entry >> (n % 2 * 4) & 0xFFF,
                    Kind::Fat16 => entry,
                    _ => entry & 0x0FFF_FFFF,
                };
                if entry != 0 {
                    used[((n - FIRST) / 8) as usize] |= 1 << ((n - FIRST) % 8);
                }
            }
        }
        Ok(())
    }

    /// Set what the table says of cluster `n`, in all its copies.
    fn set_next(&mut self, n: u32, next: Next) -> Result<(), Error> {
        let (at, length) = self.layout.entry(n);
        let value = match next {
            Next::Free => 0,
            Next::End => u32::MAX,
            Next::To(next) => next,
        };
        let mut before = [0; 4];
        self.disk.read(at, &mut before[..length])?;
        let before = u32::from_le_bytes(before);
        let after = match self.kind {
            Kind::Fat12 => {
                let shift = n % 2 * 4;
                before & !(0xFFF << shift) | (value & 0xFFF) << shift
            }
            Kind::Fat16 | Kind::ExFat => value,
            Kind::Fat32 => before & 0xF000_0000 | value & 0x0FFF_FFFF,
        };
        for copy in 0..self.layout.tables {
            self.disk.write(at + copy * self.layout.table_length, &after.to_le_bytes()[..length])?;
        }
        Ok(())
    }

    /// Clusters from `first` on are used now, or aren't any more.
    fn set_used(&mut self, first: u32, count: u32, now: bool) -> Result<(), Error> {
        for index in first - FIRST..first - FIRST + count {
            let changes = self.changes.as_mut().ok_or(Error::DeviceFailed)?;
            let (byte, bit) = (index as usize / 8, 1u8 << (index % 8));
            if (changes.used[byte] & bit != 0) == now {
                continue; // (freed twice, by a damaged volume)
            }
            changes.used[byte] ^= bit;
            changes.free = if now { changes.free - 1 } else { changes.free + 1 };
        }
        if self.kind == Kind::ExFat && count > 0 {
            let changes = self.changes.as_mut().ok_or(Error::DeviceFailed)?;
            for byte in (first - FIRST) as usize / 8..=(first - FIRST + count - 1) as usize / 8 {
                let (at, _) = changes.bitmap.find(&self.layout, &mut self.disk, byte as u64, 1)?.ok_or(Error::DeviceFailed)?;
                let mut value = changes.used[byte];
                if byte + 1 == changes.used.len() && self.layout.clusters % 8 != 0 {
                    value &= !(0xFF << (self.layout.clusters % 8)); // as we found it
                }
                self.disk.write(at, &[value])?;
            }
        }
        Ok(())
    }

    /// Take up to `wanted` free clusters that follow each other: from
    /// `after` on, if that one's free. The first, and how many.
    fn take(&mut self, after: Option<u32>, wanted: u32) -> Result<(u32, u32), Error> {
        let clusters = self.layout.clusters;
        let changes = self.changes()?;
        let used = &changes.used;
        let is_free = |index: u32| used[index as usize / 8] >> (index % 8) & 1 == 0;
        let search = |range: Range<u32>| {
            let mut index = range.start;
            while index < range.end {
                if index % 8 == 0 && used[index as usize / 8] == 0xFF {
                    index += 8;
                } else if is_free(index) {
                    return Some(index);
                } else {
                    index += 1;
                }
            }
            None
        };
        let near = after.map(|after| after - FIRST).filter(|index| *index < clusters && is_free(*index));
        let first = near.or_else(|| search(changes.hint..clusters)).or_else(|| search(0..changes.hint)).ok_or(Error::DiskFull)?;
        let count = (first..clusters.min(first.saturating_add(wanted))).take_while(|index| is_free(*index)).count() as u32;
        changes.hint = if first + count < clusters { first + count } else { 0 };
        self.set_used(first + FIRST, count, true)?;
        Ok((first + FIRST, count))
    }

    /// See that something has `wanted` clusters. DiskFull, and nothing
    /// changed, if there aren't enough.
    fn grow(&mut self, clusters: &mut Clusters, wanted: u32) -> Result<(), Error> {
        let mut have = clusters.count(self)?;
        // All of its last cluster can be used, not only up to its size.
        if let Place::Row(_, length) = &mut clusters.place {
            *length = have as u64 * self.layout.cluster;
        }
        if wanted <= have {
            return Ok(());
        }
        if wanted - have > self.changes()?.free {
            return Err(Error::DiskFull);
        }
        while have < wanted {
            let last = (have > 0).then(|| clusters.cluster(have - 1));
            let (first, count) = self.take(last.map(|last| last + 1), wanted - have)?;
            match clusters.place {
                // exFAT needs no table as long as they follow each other.
                Place::Row(begin, _) if last.is_none_or(|last| last + 1 == first) => {
                    let begin = if have == 0 { first } else { begin };
                    clusters.place = Place::Row(begin, (have + count) as u64 * self.layout.cluster);
                }
                place => {
                    if let Place::Row(begin, _) = place {
                        for n in begin..begin + have - 1 {
                            self.set_next(n, Next::To(n + 1))?;
                        }
                        clusters.place = Place::Chain(begin);
                        clusters.runs = alloc::vec![(0, begin, have)];
                    }
                    for n in first..first + count {
                        self.set_next(n, if n + 1 < first + count { Next::To(n + 1) } else { Next::End })?;
                    }
                    match last {
                        Some(last) => self.set_next(last, Next::To(first))?,
                        None => clusters.place = Place::Chain(first),
                    }
                    clusters.add(have, first, count)?;
                    clusters.ended = true;
                }
            }
            have += count;
        }
        Ok(())
    }

    /// Free all of something's clusters but the first `kept`.
    fn cut(&mut self, clusters: &mut Clusters, kept: u32) -> Result<(), Error> {
        let have = clusters.count(self)?;
        if kept >= have {
            return Ok(());
        }
        match clusters.place {
            Place::Row(first, _) => {
                self.set_used(first + kept, have - kept, false)?;
                clusters.place = if kept == 0 { Place::Row(0, 0) } else { Place::Row(first, kept as u64 * self.layout.cluster) };
            }
            _ => {
                while let Some((begin, cluster, count)) = clusters.runs.pop() {
                    let stay = kept.saturating_sub(begin).min(count);
                    self.set_used(cluster + stay, count - stay, false)?;
                    if self.kind != Kind::ExFat {
                        for n in cluster + stay..cluster + count {
                            self.set_next(n, Next::Free)?;
                        }
                    }
                    if stay > 0 {
                        self.set_next(cluster + stay - 1, Next::End)?;
                        clusters.runs.push((begin, cluster, stay));
                        break;
                    }
                }
                if kept == 0 {
                    *clusters = Clusters::new(self.nowhere());
                }
            }
        }
        Ok(())
    }

    /// Where an empty file is.
    fn nowhere(&self) -> Place {
        if self.kind == Kind::ExFat { Place::Row(0, 0) } else { Place::Chain(0) }
    }

    // ---- Open files ----

    /// Write to an open file from byte `at` on. How much, which is less if
    /// there's no more room.
    pub fn write(&mut self, open: u32, at: u64, data: &[u8], now: i64) -> Result<usize, Error> {
        if data.is_empty() {
            return Ok(0);
        }
        self.begin()?;
        self.with(open, |volume, item, clusters| {
            let most = if volume.kind == Kind::ExFat { i64::MAX as u64 } else { FAT_LONGEST };
            if at >= most {
                return Err(Error::FileTooLarge);
            }
            let cluster = volume.layout.cluster;
            let room = (clusters.count(volume)? as u64 + volume.changes()?.free as u64) * cluster;
            if at >= room {
                return Err(Error::DiskFull);
            }
            let end = (at.saturating_add(data.len() as u64)).min(most).min(room);
            volume.grow(clusters, end.div_ceil(cluster) as u32)?;
            item.place = clusters.place;
            // What was skipped reads as zeros.
            let data = &data[..(end - at) as usize];
            if let Err(why) = volume.fill(item, clusters, at).and_then(|()| volume.put(clusters, at, data)) {
                // It keeps no more room than it needs.
                volume.cut(clusters, item.size.div_ceil(cluster) as u32)?;
                return Err(why);
            }
            item.size = item.size.max(end);
            item.written = item.written.max(end);
            item.modified = now;
            Ok(data.len())
        })
    }

    /// Make an open file this long.
    pub fn set_size(&mut self, open: u32, size: u64, now: i64) -> Result<(), Error> {
        if self.kind != Kind::ExFat && size > FAT_LONGEST {
            return Err(Error::FileTooLarge);
        }
        self.begin()?;
        self.with(open, |volume, item, clusters| {
            let wanted = u32::try_from(size.div_ceil(volume.layout.cluster)).map_err(|_| Error::DiskFull)?;
            if size > item.size {
                volume.grow(clusters, wanted)?;
                item.place = clusters.place;
                // exFAT can say how much of it was ever written.
                if volume.kind != Kind::ExFat
                    && let Err(why) = volume.fill(item, clusters, size)
                {
                    volume.cut(clusters, item.size.div_ceil(volume.layout.cluster) as u32)?;
                    return Err(why);
                }
            } else {
                volume.cut(clusters, wanted)?;
                item.place = clusters.place;
                item.written = item.written.min(size);
            }
            item.size = size;
            item.modified = now;
            Ok(())
        })
    }

    /// Do something with an open file, and remember that it's changed.
    fn with<T>(&mut self, open: u32, act: impl FnOnce(&mut Self, &mut Item, &mut Clusters) -> Result<T, Error>) -> Result<T, Error> {
        let file = self.open.get_mut(&open).ok_or(Error::NotOpen)?;
        let mut item = file.item;
        let mut clusters = core::mem::replace(&mut file.clusters, Clusters::new(item.place));
        let result = act(self, &mut item, &mut clusters);
        let file = self.open.get_mut(&open).ok_or(Error::NotOpen)?;
        // (Even if it failed: it may have got some of its clusters.)
        item.place = clusters.place;
        (file.item, file.clusters, file.changed) = (item, clusters, true);
        result
    }

    /// Write zeros from where a file has been written to, up to `until`.
    fn fill(&mut self, item: &mut Item, clusters: &mut Clusters, until: u64) -> Result<(), Error> {
        const ZEROS: [u8; 4096] = [0; 4096];
        while item.written < until {
            let count = (until - item.written).min(ZEROS.len() as u64) as usize;
            self.put(clusters, item.written, &ZEROS[..count])?;
            item.written += count as u64;
            item.size = item.size.max(item.written);
        }
        Ok(())
    }

    fn put(&mut self, clusters: &mut Clusters, at: u64, data: &[u8]) -> Result<(), Error> {
        let mut done = 0;
        while done < data.len() {
            let left = data.len() - done;
            let (to, there) = clusters.find(&self.layout, &mut self.disk, at + done as u64, left as u64)?.ok_or(Error::DeviceFailed)?;
            let count = there.min(left as u64) as usize;
            self.disk.write_data(to, &data[done..done + count])?;
            done += count;
        }
        Ok(())
    }

    /// One user less. The last one of a file that's been removed takes its
    /// clusters along.
    pub fn close(&mut self, number: u32) -> Result<(), Error> {
        let Some(open) = self.open.get_mut(&number) else { return Ok(()) };
        open.users -= 1;
        if open.users > 0 {
            return Ok(());
        }
        let result = self.describe(number);
        let Some(mut open) = self.open.remove(&number) else { return Ok(()) };
        if open.entries.is_none() {
            self.begin()?;
            self.cut(&mut open.clusters, 0)?;
        }
        result
    }

    /// Have an open file's entries say how it is now.
    fn describe(&mut self, number: u32) -> Result<(), Error> {
        let Some(open) = self.open.get_mut(&number).filter(|open| open.changed) else { return Ok(()) };
        open.changed = false;
        let item = open.item;
        let Some(entries) = open.entries.clone() else { return Ok(()) };
        self.rewrite(&entries, &item)
    }

    fn rewrite(&mut self, at: &[u64], item: &Item) -> Result<(), Error> {
        let mut entries = self.entries(at)?;
        let mut two = self.two(&entries);
        entries::describe(self.kind, &mut two, item, Some(item.modified).filter(|time| *time != 0));
        if self.kind == Kind::ExFat {
            entries[..2].copy_from_slice(&two);
            entries::sum(&mut entries);
        } else if let Some(last) = entries.last_mut() {
            *last = two[0];
        }
        self.put_entries(at, &entries)
    }

    fn entries(&mut self, at: &[u64]) -> Result<Vec<Entry>, Error> {
        let mut entries = alloc::vec![[0; ENTRY]; at.len()];
        for (at, entry) in at.iter().zip(&mut entries) {
            self.disk.read(*at, entry)?;
        }
        Ok(entries)
    }

    fn put_entries(&mut self, at: &[u64], entries: &[Entry]) -> Result<(), Error> {
        at.iter().zip(entries).try_for_each(|(at, entry)| self.disk.write(*at, entry))
    }

    /// The two that describe it, of all its entries.
    fn two(&self, entries: &[Entry]) -> [Entry; 2] {
        if self.kind == Kind::ExFat { [entries[0], entries[1]] } else { [entries[entries.len() - 1], [0; ENTRY]] }
    }

    // ---- Names ----

    /// Make a file or directory. There mustn't be one of that name.
    pub fn create(&mut self, parent: &Found, name: &str, is_dir: bool, now: i64) -> Result<Found, Error> {
        let units = entries::units(name)?;
        if !parent.item.is_dir {
            return Err(Error::NotADirectory);
        }
        self.begin()?;
        let mut item = Item { is_dir, size: 0, modified: now, place: self.nowhere(), written: 0 };
        let mut clusters = Clusters::new(item.place);
        let mut two = entries::new(self.kind, is_dir, now);
        if is_dir {
            self.grow(&mut clusters, 1)?;
            item.place = clusters.place;
            let at = self.layout.address(clusters.cluster(0));
            self.clear(at)?;
            if self.kind != Kind::ExFat {
                let mut dots = two[0];
                for (index, (name, place)) in [(b".          ", item.place), (b"..         ", self.above(parent))].into_iter().enumerate() {
                    dots[..11].copy_from_slice(name);
                    let mut two = [dots, dots];
                    entries::describe(self.kind, &mut two, &Item { place, ..item }, None);
                    self.disk.write(at + (index * ENTRY) as u64, &two[0])?;
                }
            }
        }
        entries::describe(self.kind, &mut two, &item, Some(now));
        match self.insert(parent, name, &units, &two) {
            Ok(entries) => Ok(Found { item, entries, way: parent.way.iter().copied().chain([parent.item.place]).collect() }),
            Err(why) => {
                self.cut(&mut clusters, 0)?;
                Err(why)
            }
        }
    }

    /// What a directory in `parent` says of it: the root is 0, wherever it
    /// is.
    fn above(&self, parent: &Found) -> Place {
        if parent.way.is_empty() { Place::Chain(0) } else { parent.item.place }
    }

    /// Make a directory's new cluster empty.
    fn clear(&mut self, at: u64) -> Result<(), Error> {
        const ZEROS: [u8; 512] = [0; 512];
        (0..self.layout.cluster / 512).try_for_each(|n| self.disk.write(at + n * 512, &ZEROS))
    }

    /// Give something its entries in a directory. Where they are.
    fn insert(&mut self, parent: &Found, name: &str, units: &[u16], two: &[Entry; 2]) -> Result<Vec<u64>, Error> {
        let bytes = self.directory(&parent.item)?;
        let new = if self.kind == Kind::ExFat {
            let capitals = &self.changes()?.capitals;
            entries::exfat(units, two, |unit| capitals.get(unit as usize).copied().unwrap_or(unit))
        } else {
            let is_name = |entry: &&[u8]| entry[0] != 0xE5 && entry[11] & 0x3F != IS_LONG_NAME && entry[11] & IS_VOLUME_NAME == 0;
            let taken: BTreeSet<Short> = bytes.chunks_exact(ENTRY).filter(is_name).map(|entry| entry[..11].try_into().unwrap()).collect();
            let (short, exact) = entries::short(name, &taken)?;
            entries::fat(units, short, exact, &two[0])
        };
        let kind = self.kind;
        let is_free = |entry: &[u8]| if kind == Kind::ExFat { entry[0] & 0x80 == 0 } else { entry[0] == 0xE5 };
        // Where enough free ones are together, or from the end on.
        let (mut first, mut count) = (0, 0);
        for (index, entry) in bytes.chunks_exact(ENTRY).enumerate() {
            if count == new.len() {
                break;
            }
            (first, count) = if !is_free(entry) { (index + 1, 0) } else { (first, count + 1) };
        }
        let end = bytes.len() / ENTRY;
        let mut clusters = Clusters::new(parent.item.place);
        if first + new.len() > end {
            self.lengthen(parent, &mut clusters, ((first + new.len()) * ENTRY) as u64)?;
        }
        let at = self.addresses(clusters.place, first..first + new.len())?;
        // What comes after the last one has to say so.
        if first + new.len() > end {
            let next = ((first + new.len()) * ENTRY) as u64;
            if let Some((at, _)) = clusters.find(&self.layout, &mut self.disk, next, 1)? {
                self.disk.write(at, &[0; ENTRY])?;
            }
        }
        self.put_entries(&at, &new)?;
        Ok(at)
    }

    /// See that a directory has room for `length` bytes.
    fn lengthen(&mut self, directory: &Found, clusters: &mut Clusters, length: u64) -> Result<(), Error> {
        if let Place::Fixed(_, most) = clusters.place {
            return if length <= most { Ok(()) } else { Err(Error::DiskFull) };
        }
        if length > DIRECTORY_LONGEST {
            return Err(Error::DiskFull);
        }
        let (have, wanted) = (clusters.count(self)?, length.div_ceil(self.layout.cluster) as u32);
        if wanted <= have {
            return Ok(());
        }
        self.grow(clusters, wanted)?;
        for index in have..wanted {
            let at = self.layout.address(clusters.cluster(index));
            self.clear(at)?;
        }
        // With exFAT its own entries say how long it is.
        if self.kind == Kind::ExFat && !directory.entries.is_empty() {
            let item = Item { place: clusters.place, size: wanted as u64 * self.layout.cluster, ..directory.item };
            self.rewrite(&directory.entries, &item)?;
        }
        Ok(())
    }

    /// Mark entries as free.
    fn erase(&mut self, at: &[u64]) -> Result<(), Error> {
        for at in at {
            let mut first = [0];
            self.disk.read(*at, &mut first)?;
            first[0] = if self.kind == Kind::ExFat { first[0] & 0x7F } else { 0xE5 };
            self.disk.write(*at, &first)?;
        }
        Ok(())
    }

    fn is_empty(&mut self, directory: &Item) -> Result<bool, Error> {
        let mut empty = true;
        self.scan(directory, |_, _, _| {
            empty = false;
            false
        })?;
        Ok(empty)
    }

    /// Remove a file, or an empty directory. What's open stays readable
    /// until it's closed.
    pub fn remove(&mut self, found: &Found) -> Result<(), Error> {
        if found.item.is_dir && !self.is_empty(&found.item)? {
            return Err(Error::NotEmpty);
        }
        self.begin()?;
        self.erase(&found.entries)?;
        self.let_go(found)
    }

    /// Something has lost its entries.
    fn let_go(&mut self, found: &Found) -> Result<(), Error> {
        match self.known(&found.entries).and_then(|number| self.open.get_mut(&number)) {
            Some(open) => {
                open.entries = None;
                Ok(())
            }
            None => self.cut(&mut Clusters::new(found.item.place), 0),
        }
    }

    /// Give something another name, in the same directory or another. If
    /// something has that name, it's replaced.
    pub fn rename(&mut self, from: &Found, parent: &Found, name: &str, there: Option<&Found>) -> Result<(), Error> {
        let units = entries::units(name)?;
        // A directory can't go into itself.
        if from.item.is_dir && parent.way.iter().chain([&parent.item.place]).any(|place| *place == from.item.place) {
            return Err(Error::InvalidArgument);
        }
        // Other capitals for the same thing.
        let there = there.filter(|there| there.entries != from.entries);
        if let Some(there) = there {
            match (from.item.is_dir, there.item.is_dir) {
                (true, false) => return Err(Error::NotADirectory),
                (false, true) => return Err(Error::IsADirectory),
                (true, true) if !self.is_empty(&there.item)? => return Err(Error::NotEmpty),
                _ => {}
            }
        }
        self.begin()?;
        let open = self.known(&from.entries);
        if let Some(open) = open {
            self.describe(open)?;
        }
        let old = self.entries(&from.entries)?;
        let replaced = there.map(|there| self.entries(&there.entries)).transpose()?;
        // First the old names, so that the new one can have their places.
        self.erase(&from.entries)?;
        if let Some(there) = there {
            self.erase(&there.entries)?;
        }
        let two = self.two(&old);
        let at = match self.insert(parent, name, &units, &two) {
            Ok(at) => at,
            Err(why) => {
                self.put_entries(&from.entries, &old)?;
                if let (Some(there), Some(replaced)) = (there, replaced) {
                    self.put_entries(&there.entries, &replaced)?;
                }
                return Err(why);
            }
        };
        // (Before the open file gets its new entries, which may be where
        // the replaced one's were.)
        if let Some(there) = there {
            self.let_go(there)?;
        }
        if let Some(open) = open.and_then(|number| self.open.get_mut(&number)) {
            open.entries = Some(at);
        }
        // A directory knows which one it's in.
        if from.item.is_dir && self.kind != Kind::ExFat && from.way.last() != Some(&parent.item.place) {
            let above = self.addresses(from.item.place, 1..2)?;
            let mut entry = self.entries(&above)?;
            if entry[0].starts_with(b"..         ") && entry[0][11] & IS_DIRECTORY != 0 {
                let mut two = [entry[0], entry[0]];
                let item = Item { place: self.above(parent), modified: 0, ..from.item };
                entries::describe(self.kind, &mut two, &item, None);
                entry[0] = two[0];
                self.put_entries(&above, &entry)?;
            }
        }
        Ok(())
    }

    /// Say when something was last changed. Nothing keeps that of the root.
    pub fn set_modified(&mut self, found: &Found, modified: i64) -> Result<(), Error> {
        if found.entries.is_empty() {
            return Ok(());
        }
        self.begin()?;
        if let Some(open) = self.known(&found.entries).and_then(|number| self.open.get_mut(&number)) {
            open.item.modified = modified;
            open.changed = true;
            return Ok(());
        }
        // (A directory's length isn't in `item`, and stays.)
        let size = match found.item.place {
            Place::Chain(_) if found.item.is_dir && self.kind == Kind::ExFat => number(&self.entries(&found.entries)?[1], 24, 8),
            _ => found.item.size,
        };
        self.rewrite(&found.entries, &Item { modified, size, ..found.item })
    }

    // ---- The whole of it ----

    pub fn usage(&mut self) -> Result<Usage, Error> {
        self.look()?;
        let free = self.changes()?.free as u64;
        Ok(Usage { cluster: self.layout.cluster, clusters: self.layout.clusters as u64, free })
    }

    /// Whether something is still to be written.
    pub fn is_changed(&self) -> bool {
        self.changes.as_ref().is_some_and(|changes| changes.marked)
    }

    /// Write everything, and say that the volume is whole.
    pub fn flush(&mut self) -> Result<(), Error> {
        if let Some(why) = self.changes.as_mut().and_then(|changes| changes.trouble.take()) {
            return Err(why);
        }
        if !self.is_changed() {
            return Ok(());
        }
        let result = self.write_all();
        if let Ok(changes) = self.changes() {
            changes.marked = result.is_err();
        }
        result
    }

    /// The same, for when nobody's there to be told: the next one is, who
    /// writes something.
    pub fn flush_quietly(&mut self) -> Result<(), Error> {
        let result = if self.is_changed() { self.flush() } else { Ok(()) };
        if let (Err(why), Ok(changes)) = (result, self.changes()) {
            changes.trouble = Some(why);
        }
        result
    }

    fn write_all(&mut self) -> Result<(), Error> {
        let numbers: Vec<u32> = self.open.keys().copied().collect();
        for number in numbers {
            self.describe(number)?;
        }
        let changes = self.changes()?;
        let (free, hint, was_marked) = (changes.free, changes.hint, changes.was_marked);
        if let Some(at) = self.layout.counts {
            let mut sector = [0; 512];
            self.disk.read(at, &mut sector)?;
            if sector.starts_with(b"RRaA") && sector[484..488] == *b"rrAa" {
                let mut new = sector;
                new[488..492].copy_from_slice(&free.to_le_bytes());
                new[492..496].copy_from_slice(&(hint + FIRST).to_le_bytes());
                if new != sector {
                    self.disk.write(at, &new)?;
                }
            }
        }
        self.disk.flush()?;
        self.disk.source().flush()?;
        if !was_marked {
            self.mark(false)?;
        }
        Ok(())
    }
}

/// exFAT's table of capital letters. 0xFFFF means that the next so many
/// have none.
fn capital_letters(table: &[u8]) -> Vec<u16> {
    let mut capitals = Vec::new();
    let mut units = table.chunks_exact(2).map(|pair| number(pair, 0, 2) as u16);
    while let Some(unit) = units.next().filter(|_| capitals.len() < 1 << 16) {
        if unit == 0xFFFF {
            let from = capitals.len();
            let until = (from + units.next().unwrap_or(0) as usize).min(1 << 16);
            capitals.extend((from..until).map(|unit| unit as u16));
        } else {
            capitals.push(unit);
        }
    }
    capitals
}
