// ============================================================
// fat/cache.rs
// What's been read of a volume's tables and directories, and what's still
// to be written: single sectors of those, and the end of what's written to
// a file, so that many small writes become few large ones.
// ============================================================

use super::Source;
use crate::error::Error;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

const SECTOR: u64 = 512;
/// So many sectors are read at once.
const AHEAD: u64 = 8;
/// So many are kept: 2 MiB.
const KEPT_MOST: usize = 4096;
/// The most that's written at once.
pub const LARGE: usize = 64 << 10;

struct Sector {
    bytes: Box<[u8; SECTOR as usize]>,
    changed: bool,
}

pub struct Cache<S> {
    source: S,
    /// How many whole sectors there are.
    end: u64,
    sectors: BTreeMap<u64, Sector>,
    /// How many of them are changed.
    changed: usize,
    /// Files' contents that aren't written yet, and where they go.
    waiting: Vec<u8>,
    waiting_at: u64,
}

impl<S: Source> Cache<S> {
    pub fn new(source: S, size: u64) -> Cache<S> {
        Cache { source, end: size / SECTOR, sectors: BTreeMap::new(), changed: 0, waiting: Vec::new(), waiting_at: 0 }
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    /// How many sectors of tables and directories are to be written.
    pub fn changed(&self) -> usize {
        self.changed
    }

    /// Have the sectors with bytes `at` to `at + length` here.
    fn fetch(&mut self, at: u64, length: usize) -> Result<(), Error> {
        let (mut sector, last) = (at / SECTOR, at.checked_add(length as u64).ok_or(Error::DeviceFailed)?.div_ceil(SECTOR));
        if last > self.end {
            return Err(Error::DeviceFailed);
        }
        if self.sectors.len() > KEPT_MOST {
            self.sectors.retain(|_, sector| sector.changed);
        }
        while sector < last {
            if self.sectors.contains_key(&sector) {
                sector += 1;
                continue;
            }
            let begin = sector / AHEAD * AHEAD;
            let until = self.sectors.range(sector..last).next().map_or(last, |(there, _)| *there);
            let until = until.next_multiple_of(AHEAD).min(self.end);
            let mut bytes = alloc::vec![0; ((until - begin) * SECTOR) as usize];
            self.source.read(begin * SECTOR, &mut bytes)?;
            for (number, bytes) in (begin..until).zip(bytes.chunks_exact(SECTOR as usize)) {
                // (Not over one that's changed.)
                self.sectors.entry(number).or_insert_with(|| Sector { bytes: Box::new(bytes.try_into().unwrap()), changed: false });
            }
            sector = until;
        }
        Ok(())
    }

    /// Read from a table or directory.
    pub fn read(&mut self, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.fetch(at, buffer.len())?;
        let mut done = 0;
        while done < buffer.len() {
            let from = at + done as u64;
            let within = (from % SECTOR) as usize;
            let count = (SECTOR as usize - within).min(buffer.len() - done);
            let sector = &self.sectors.get(&(from / SECTOR)).ok_or(Error::DeviceFailed)?.bytes;
            buffer[done..done + count].copy_from_slice(&sector[within..within + count]);
            done += count;
        }
        Ok(())
    }

    /// Change a table or directory. It's written later, by `flush`.
    pub fn write(&mut self, at: u64, data: &[u8]) -> Result<(), Error> {
        let mut done = 0;
        while done < data.len() {
            let to = at + done as u64;
            let (number, within) = (to / SECTOR, (to % SECTOR) as usize);
            let count = (SECTOR as usize - within).min(data.len() - done);
            if number >= self.end {
                return Err(Error::DeviceFailed);
            }
            if count < SECTOR as usize {
                self.fetch(to, count)?;
            }
            let sector = self.sectors.entry(number).or_insert_with(|| Sector { bytes: Box::new([0; SECTOR as usize]), changed: false });
            sector.bytes[within..within + count].copy_from_slice(&data[done..done + count]);
            self.changed += !sector.changed as usize;
            sector.changed = true;
            done += count;
        }
        Ok(())
    }

    /// Read much at once, without keeping it.
    pub fn read_past(&mut self, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.source.read(at, buffer)?;
        let end = at + buffer.len() as u64;
        for (number, sector) in self.sectors.range(at / SECTOR..end.div_ceil(SECTOR)).filter(|(_, sector)| sector.changed) {
            let (from, to) = ((number * SECTOR).max(at), ((number + 1) * SECTOR).min(end));
            buffer[(from - at) as usize..(to - at) as usize]
                .copy_from_slice(&sector.bytes[(from - number * SECTOR) as usize..(to - number * SECTOR) as usize]);
        }
        Ok(())
    }

    /// Read a file's contents.
    pub fn read_data(&mut self, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
        if at < self.waiting_at + self.waiting.len() as u64 && self.waiting_at < at + buffer.len() as u64 {
            self.settle()?;
        }
        self.source.read(at, buffer)
    }

    /// Write a file's contents.
    pub fn write_data(&mut self, at: u64, data: &[u8]) -> Result<(), Error> {
        // A directory may have been here before. That's over.
        let (first, last) = (at / SECTOR, (at + data.len() as u64).div_ceil(SECTOR));
        while let Some(number) = self.sectors.range(first..last).next().map(|(number, _)| *number) {
            self.changed -= self.sectors.remove(&number).is_some_and(|sector| sector.changed) as usize;
        }
        if self.waiting_at + self.waiting.len() as u64 != at {
            self.settle()?;
            self.waiting_at = at;
        }
        self.waiting.extend_from_slice(data);
        while self.waiting.len() >= LARGE {
            // Up to where a sector ends, so that none is written twice.
            let count = LARGE - (self.waiting_at % SECTOR) as usize;
            let result = self.source.write(self.waiting_at, &self.waiting[..count]);
            self.waiting.drain(..count);
            self.waiting_at += count as u64;
            result?;
        }
        Ok(())
    }

    /// Write the contents that wait. If that fails, they're lost.
    fn settle(&mut self) -> Result<(), Error> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        let result = self.source.write(self.waiting_at, &self.waiting);
        self.waiting.clear();
        result
    }

    /// Write everything: contents first, then the tables, which are at the
    /// front, and then the directories. What an entry leads to is there
    /// before it is.
    pub fn flush(&mut self) -> Result<(), Error> {
        self.settle()?;
        while self.changed > 0 {
            let mut changed = self.sectors.iter().filter(|(_, sector)| sector.changed).map(|(number, _)| *number);
            let Some(first) = changed.next() else { break };
            let count = 1 + changed.zip(first + 1..).take_while(|(number, next)| number == next).take(LARGE / SECTOR as usize - 1).count() as u64;
            let bytes: Vec<u8> = self.sectors.range(first..first + count).flat_map(|(_, sector)| sector.bytes.iter().copied()).collect();
            self.source.write(first * SECTOR, &bytes)?;
            self.sectors.range_mut(first..first + count).for_each(|(_, sector)| sector.changed = false);
            self.changed -= count as usize;
        }
        Ok(())
    }
}
