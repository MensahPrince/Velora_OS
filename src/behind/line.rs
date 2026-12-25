// ============================================================
// behind/line.rs
// The line that writes wait in (src/behind.rs), apart from where its memory
// comes from and where the stick is. tests/behind.rs tests it.
// ============================================================

use alloc::collections::{BTreeMap, VecDeque};

/// What's written between one barrier and the next.
pub struct Batch<P> {
    pub number: u64,
    pub pieces: BTreeMap<u64, P>,
    /// Nothing more is added to it: the thread is at it.
    closed: bool,
    /// The stick has to store all of it before the next.
    pub barrier: bool,
}

pub struct Line<P> {
    pub batches: VecDeque<Batch<P>>,
    /// The last number given to a batch, and the last that's done with.
    pub last: u64,
    pub done: u64,
    /// The stick has got something since it was last told to store it all.
    pub unstored: bool,
}

impl<P: AsRef<[u8]> + AsMut<[u8]>> Line<P> {
    pub const fn new() -> Line<P> {
        Line { batches: VecDeque::new(), last: 0, done: 0, unstored: false }
    }

    pub fn len(&self) -> usize {
        self.batches.iter().map(|batch| batch.pieces.len()).sum()
    }

    /// The batch that's written to now.
    pub fn open(&mut self) -> &mut Batch<P> {
        if self.batches.back().is_none_or(|batch| batch.closed || batch.barrier) {
            self.last += 1;
            self.batches.push_back(Batch { number: self.last, pieces: BTreeMap::new(), closed: false, barrier: false });
        }
        self.batches.back_mut().unwrap() // there's one now
    }

    /// Whether `piece` can be written without memory for it.
    pub fn has_place(&mut self, piece: u64) -> bool {
        self.open().pieces.contains_key(&piece)
    }

    /// Put `data` in the line as piece `piece`, in `memory` if it needs any.
    pub fn write(&mut self, piece: u64, data: &[u8], memory: Option<P>) {
        let pieces = &mut self.open().pieces;
        if let Some(there) = pieces.get_mut(&piece) {
            there.as_mut().copy_from_slice(data);
        } else if let Some(mut memory) = memory {
            memory.as_mut().copy_from_slice(data);
            pieces.insert(piece, memory);
        }
    }

    /// The newest there is of `piece`, if it's in the line.
    pub fn read(&self, piece: u64) -> Option<&[u8]> {
        self.batches.iter().rev().find_map(|batch| batch.pieces.get(&piece)).map(|data| data.as_ref())
    }

    /// What's written from now on comes after all that's been written so
    /// far. Returns the number of the batch to wait for, to know it's stored.
    pub fn barrier(&mut self) -> u64 {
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
    pub fn close_first(&mut self) -> Option<&Batch<P>> {
        let first = self.batches.front_mut()?;
        first.closed = true;
        Some(first)
    }

    /// The first batch is on the stick (and stored, if it had to be).
    pub fn finish_first(&mut self) -> Option<Batch<P>> {
        let first = self.batches.pop_front()?;
        self.done = first.number;
        self.unstored = !first.barrier;
        Some(first)
    }
}
