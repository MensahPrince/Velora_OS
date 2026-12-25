// ============================================================
// behind.rs
// What's written to the stick that Velora runs from waits here, in memory,
// and a thread takes it there. A cheap stick may need seconds for what a
// disk does at once, and whoever writes has the volume's lock, so without
// this everything that has to do with files stood still for as long.
//
// The order is kept where it matters. What's written goes into a batch.
// `barrier` ends the batch, and the thread has the stick store one for good
// before it begins with the next. So waiting isn't needed to be sure that
// one thing is there before another, only to be sure that it's there
// (`flush`: `sync`, `fsync` and shutting down).
//
// Reading looks here first. If the stick is pulled out, what waits is lost,
// and nothing more can be written.
// ============================================================

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::{Mutex, MutexGuard};
use x86_64::structures::paging::{FrameAllocator, FrameDeallocator, PhysFrame, Size4KiB};

use crate::error::Error;
use crate::memory::{self, GlobalFrameAllocator};
use crate::scheduler::{self, Channel, Wait};
use crate::time::uptime_nanos;
use crate::usb::storage;

/// What's kept is in pieces of this size.
const PIECE: usize = 4096;
const SECTORS: u64 = (PIECE / 512) as u64;
/// So many go to the stick in one command.
const TOGETHER: usize = 16;

/// The thread has something to do.
const WORK: Channel = 0xBE41 << 48;
/// It has done something.
const DONE: Channel = 0xBE41 << 48 | 1;
/// How often those who wait look for themselves.
const LOOK: u64 = 500_000_000;

// ---- The line, apart from where its memory and the stick are ----

/// What's written between one barrier and the next.
struct Batch<P> {
    number: u64,
    pieces: BTreeMap<u64, P>,
    /// Nothing more is added to it: the thread is at it.
    closed: bool,
    /// The stick has to store all of it before the next.
    barrier: bool,
}

struct Line<P> {
    batches: VecDeque<Batch<P>>,
    /// The last number given to a batch, and the last that's done with.
    last: u64,
    done: u64,
    /// The stick has got something since it was last told to store it all.
    unstored: bool,
}

impl<P: AsRef<[u8]> + AsMut<[u8]>> Line<P> {
    const fn new() -> Line<P> {
        Line { batches: VecDeque::new(), last: 0, done: 0, unstored: false }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.batches.iter().map(|batch| batch.pieces.len()).sum()
    }

    /// The batch that's written to now.
    fn open(&mut self) -> &mut Batch<P> {
        if self.batches.back().is_none_or(|batch| batch.closed || batch.barrier) {
            self.last += 1;
            self.batches.push_back(Batch { number: self.last, pieces: BTreeMap::new(), closed: false, barrier: false });
        }
        self.batches.back_mut().unwrap() // there's one now
    }

    /// Whether `piece` can be written without memory for it.
    fn has_place(&mut self, piece: u64) -> bool {
        self.open().pieces.contains_key(&piece)
    }

    /// Put `data` in the line as piece `piece`, in `memory` if it needs any.
    fn write(&mut self, piece: u64, data: &[u8], memory: Option<P>) {
        let pieces = &mut self.open().pieces;
        if let Some(there) = pieces.get_mut(&piece) {
            there.as_mut().copy_from_slice(data);
        } else if let Some(mut memory) = memory {
            memory.as_mut().copy_from_slice(data);
            pieces.insert(piece, memory);
        }
    }

    /// The newest there is of `piece`, if it's in the line.
    fn read(&self, piece: u64) -> Option<&[u8]> {
        self.batches.iter().rev().find_map(|batch| batch.pieces.get(&piece)).map(|data| data.as_ref())
    }

    /// What's written from now on comes after all that's been written so
    /// far. Returns the number of the batch to wait for, to know it's stored.
    fn barrier(&mut self) -> u64 {
        match self.batches.back_mut() {
            Some(batch) => {
                batch.barrier = true;
                batch.number
            }
            None if self.unstored => {
                let batch = self.open();
                batch.barrier = true;
                batch.number
            }
            None => self.done,
        }
    }

    /// The first batch, for the thread: nothing more is added to it.
    fn close_first(&mut self) -> Option<&Batch<P>> {
        let first = self.batches.front_mut()?;
        first.closed = true;
        Some(first)
    }

    /// The first batch is on the stick (and stored, if it had to be).
    fn finish_first(&mut self) -> Option<Batch<P>> {
        let first = self.batches.pop_front()?;
        self.done = first.number;
        self.unstored = !first.barrier;
        Some(first)
    }
}

// ---- The memory ----

/// A page of the kernel's own. (The heap is too small for this.)
struct Memory(PhysFrame);

impl Memory {
    fn new() -> Option<Memory> {
        FrameAllocator::<Size4KiB>::allocate_frame(&mut GlobalFrameAllocator).map(Memory)
    }

    fn address(&self) -> *mut u8 {
        (memory::physical_memory_offset() + self.0.start_address().as_u64()).as_mut_ptr()
    }
}

// Safety, for both: the frame is this one's alone.
impl AsRef<[u8]> for Memory {
    fn as_ref(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.address(), PIECE) }
    }
}

impl AsMut<[u8]> for Memory {
    fn as_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.address(), PIECE) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        unsafe { GlobalFrameAllocator.deallocate_frame(self.0) };
    }
}

// ---- The stick ----

struct Stick {
    id: u32,
    line: Line<Memory>,
    /// Something couldn't be written. What came after it would make no
    /// sense without it.
    failed: Option<Error>,
}

static STICK: Mutex<Option<Stick>> = Mutex::new(None);
/// How many pieces are in the line.
static WAITING: AtomicUsize = AtomicUsize::new(0);
/// How many threads want to read from the stick: they go first.
static READERS: AtomicUsize = AtomicUsize::new(0);

/// Take `STICK`, letting other threads run while someone else has it.
fn stick() -> MutexGuard<'static, Option<Stick>> {
    loop {
        if let Some(guard) = STICK.try_lock() {
            return guard;
        }
        scheduler::yield_now();
    }
}

/// From here on, what's written to stick `id` goes through here.
pub fn start(id: u32) {
    let before = stick().replace(Stick { id, line: Line::new(), failed: None });
    if before.is_none() {
        scheduler::spawn(writer);
    }
}

/// The most that waits: a sixteenth of the memory, and at most 64 MiB.
fn most() -> usize {
    let (total, _) = memory::memory_stats();
    (total as usize / 16).min(64 << 20) / PIECE
}

/// Whether what's at `lba`, `bytes` long, can wait here.
fn fits(lba: u64, bytes: usize) -> bool {
    lba.is_multiple_of(SECTORS) && bytes.is_multiple_of(PIECE)
}

pub fn read(id: u32, lba: u64, buffers: &mut [&mut [u8]]) -> Result<(), Error> {
    // What's in the line is taken first: once it isn't there any more, the
    // stick has it. The rest is read in runs, as few as there can be.
    let mut left: Vec<(u64, Vec<&mut [u8]>)> = Vec::new();
    {
        let guard = stick();
        let line = guard.as_ref().filter(|stick| stick.id == id).map(|stick| &stick.line);
        let mut at = lba;
        for buffer in buffers.iter_mut() {
            let mut buffer: &mut [u8] = buffer;
            while !buffer.is_empty() {
                // Up to the end of the piece it's in.
                let within = (at % SECTORS) as usize * 512;
                let (part, rest) = buffer.split_at_mut(buffer.len().min(PIECE - within));
                let start = at;
                at += (part.len() / 512) as u64;
                buffer = rest;
                if let Some(data) = line.and_then(|line| line.read(start / SECTORS)) {
                    part.copy_from_slice(&data[within..within + part.len()]);
                    continue;
                }
                match left.last_mut() {
                    Some((first, run)) if *first + run.iter().map(|part| part.len() as u64 / 512).sum::<u64>() == start => run.push(part),
                    _ => left.push((start, vec![part])),
                }
            }
        }
    }
    READERS.fetch_add(1, Ordering::Relaxed);
    let result = left.iter_mut().try_for_each(|(first, run)| storage::read_sectors(id, *first, run));
    READERS.fetch_sub(1, Ordering::Relaxed);
    result
}

pub fn write(id: u32, lba: u64, buffers: &[&[u8]]) -> Result<(), Error> {
    let ours = stick().as_ref().is_some_and(|stick| stick.id == id);
    if !ours {
        return storage::write_sectors(id, lba, buffers);
    }
    if !fits(lba, 0) || buffers.iter().any(|buffer| !fits(0, buffer.len())) {
        // Not in whole pieces: after all the others, then.
        flush(id)?;
        if let Some(stick) = stick().as_mut() {
            stick.line.unstored = true;
        }
        return storage::write_sectors(id, lba, buffers);
    }
    let mut piece = lba / SECTORS;
    for data in buffers.iter().flat_map(|buffer| buffer.chunks(PIECE)) {
        put(piece, data)?;
        piece += 1;
    }
    scheduler::wake(WORK);
    Ok(())
}

/// Put one piece in the line, once there's room.
fn put(piece: u64, data: &[u8]) -> Result<(), Error> {
    loop {
        let wait = Wait::new(&[DONE], Some(uptime_nanos() + LOOK));
        {
            let mut guard = stick();
            let stick = guard.as_mut().ok_or(Error::DeviceFailed)?;
            if let Some(why) = stick.failed {
                return Err(why);
            }
            if stick.line.has_place(piece) {
                stick.line.write(piece, data, None);
                return Ok(());
            }
            let waiting = WAITING.load(Ordering::Relaxed);
            let memory = if waiting < most() { Memory::new() } else { None };
            if memory.is_some() {
                stick.line.write(piece, data, memory);
                WAITING.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            if waiting == 0 {
                return Err(Error::OutOfMemory); // nothing that would give any back
            }
        }
        scheduler::wake(WORK);
        wait.sleep();
    }
}

/// What's written from now on is only stored once all that has been
/// written so far is.
pub fn barrier(id: u32) -> Result<(), Error> {
    let mut guard = stick();
    match guard.as_mut().filter(|stick| stick.id == id) {
        Some(stick) => {
            stick.line.barrier();
            let failed = stick.failed;
            drop(guard);
            scheduler::wake(WORK);
            failed.map_or(Ok(()), Err)
        }
        None => {
            drop(guard);
            storage::flush(id)
        }
    }
}

/// Wait until all that's been written so far is stored for good.
pub fn flush(id: u32) -> Result<(), Error> {
    barrier(id)?;
    let Some(number) = stick().as_mut().filter(|stick| stick.id == id).map(|stick| stick.line.barrier()) else { return Ok(()) };
    loop {
        let wait = Wait::new(&[DONE], Some(uptime_nanos() + LOOK));
        if let Some(stick) = stick().as_ref() {
            if let Some(why) = stick.failed {
                return Err(why);
            }
            if stick.line.done >= number {
                return Ok(());
            }
        }
        wait.sleep();
    }
}

/// Whether anything still has to go to the stick.
pub fn is_waiting() -> bool {
    WAITING.load(Ordering::Relaxed) > 0
}

/// For a program that's about to write to a file, while nothing is locked:
/// one that writes much faster than the stick is held up here, a little at
/// a time, rather than everybody where the line is full.
pub fn pace() {
    const LITTLE: u64 = 50_000_000;
    let waiting = WAITING.load(Ordering::Relaxed);
    if waiting > 0 && waiting > most() / 2 {
        Wait::new(&[], Some(uptime_nanos() + LITTLE)).sleep();
    }
}

/// The thread that takes it to the stick.
fn writer() -> ! {
    scheduler::set_current_name(b"stick");
    loop {
        let wait = Wait::new(&[WORK], None);
        let work = {
            let mut guard = stick();
            guard.as_mut().and_then(|stick| {
                let batch = stick.line.close_first()?;
                let pieces: Vec<(u64, &'static [u8])> = batch
                    .pieces
                    .iter()
                    // Safety: a closed batch isn't changed, and only this
                    // thread takes it out of the line, below.
                    .map(|(piece, data)| (*piece, unsafe { core::slice::from_raw_parts(data.address() as *const u8, PIECE) }))
                    .collect();
                Some((stick.id, pieces, batch.number, stick.failed))
            })
        };
        let Some((id, pieces, number, failed)) = work else {
            wait.sleep();
            continue;
        };
        drop(wait);
        // (Nothing after what couldn't be written.)
        let mut result = failed.map_or_else(|| write_pieces(id, &pieces), Err);
        // A barrier may have come in the meantime.
        let mut stored = false;
        let batch = loop {
            let mut guard = stick();
            let Some(stick) = guard.as_mut() else { break None };
            if result.is_ok() && !stored && stick.line.batches.front().is_some_and(|batch| batch.number == number && batch.barrier) {
                drop(guard);
                result = storage::flush(id);
                stored = true;
                continue;
            }
            if let Err(why) = result {
                if stick.failed.is_none() {
                    crate::serial_println!("[fs]    FAILED: the stick with the files can't be written to ({:?})", why);
                }
                stick.failed = Some(why);
            }
            break stick.line.finish_first();
        };
        if let Some(batch) = batch {
            WAITING.fetch_sub(batch.pieces.len(), Ordering::Relaxed);
        }
        scheduler::wake(DONE);
    }
}

/// Write them, in order, those that follow each other together.
fn write_pieces(id: u32, pieces: &[(u64, &[u8])]) -> Result<(), Error> {
    for run in pieces.chunk_by(|a, b| a.0 + 1 == b.0).flat_map(|run| run.chunks(TOGETHER)) {
        // (Not without end: there may always be somebody.)
        const POLITE: u64 = 20_000_000;
        let until = uptime_nanos() + POLITE;
        while READERS.load(Ordering::Relaxed) > 0 && uptime_nanos() < until {
            scheduler::yield_now();
        }
        let data: Vec<&[u8]> = run.iter().map(|(_, data)| *data).collect();
        storage::write_sectors(id, run[0].0 * SECTORS, &data)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random writes, reads and barriers against a plain copy, while a
    /// "stick" gets the batches one by one. Pulled out after any of them, it
    /// has to have what was there at some barrier, with none left out.
    #[test_case]
    fn the_line_keeps_the_order() {
        const PIECES: usize = 8;
        let mut line: Line<Vec<u8>> = Line::new();
        let (mut now, mut stick) = ([0u8; PIECES], [0u8; PIECES]);
        // What was there at each barrier, by the number of the batch.
        let mut at_barrier: BTreeMap<u64, [u8; PIECES]> = BTreeMap::new();
        let mut random = 12345u64;
        let mut next = |limit: u64| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (random >> 33) % limit
        };
        let mut closed = false;
        for step in 0..20_000u32 {
            let piece = next(PIECES as u64);
            match next(10) {
                0..=4 => {
                    let value = step as u8;
                    let memory = (!line.has_place(piece)).then(|| vec![0u8; 1]);
                    line.write(piece, &[value], memory);
                    now[piece as usize] = value;
                }
                5..=6 => {
                    let there = line.read(piece).map_or(stick[piece as usize], |data| data[0]);
                    assert_eq!(there, now[piece as usize]);
                }
                7 => {
                    let number = line.barrier();
                    at_barrier.insert(number, now);
                }
                8 if !closed => closed = line.close_first().is_some(),
                _ if closed => {
                    closed = false;
                    let batch = line.finish_first().unwrap();
                    batch.pieces.iter().for_each(|(piece, data)| stick[*piece as usize] = data[0]);
                    if batch.barrier {
                        assert_eq!(stick, at_barrier[&batch.number]);
                        assert!(!line.unstored);
                    }
                }
                _ => {}
            }
        }
        while line.finish_first().is_some_and(|batch| {
            batch.pieces.iter().for_each(|(piece, data)| stick[*piece as usize] = data[0]);
            true
        }) {}
        assert_eq!(stick, now);
        assert_eq!(line.len(), 0);
        assert_eq!(line.done, line.last);
    }
}
