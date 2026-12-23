// ============================================================
// regions.rs
// Which ranges of a process's addresses are taken, and as what units, for
// systems that keep account of that. Linux's programs don't need it: there
// a page is mapped or it isn't, and the page table says so. A Windows
// program first reserves addresses, perhaps far more than it'll ever use,
// gives some of them memory later, and frees each range as the unit it
// reserved.
//
// What's in here is only the ranges. Which of their pages have memory, and
// how each may be used, is still in the page table.
// ============================================================

use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region {
    pub start: u64,
    pub end: u64,
    /// It's a program's or library's file, not memory the program asked for.
    pub image: bool,
    /// The protection it was made with, as its system numbers them.
    pub protection: u32,
}

/// A process's regions, in order, none overlapping another.
#[derive(Default)]
pub struct Regions(Vec<Region>);

impl Regions {
    pub const fn new() -> Regions {
        Regions(Vec::new())
    }

    /// Where the first region that ends after `address` is in the list.
    fn position(&self, address: u64) -> usize {
        self.0.partition_point(|region| region.end <= address)
    }

    /// The region `address` is in.
    pub fn at(&self, address: u64) -> Option<Region> {
        self.0.get(self.position(address)).copied().filter(|region| region.start <= address)
    }

    /// The region all of `[start, end)` is in.
    pub fn around(&self, start: u64, end: u64) -> Option<Region> {
        self.at(start).filter(|region| end <= region.end)
    }

    /// The first region with something in `[start, end)`.
    pub fn first_in(&self, start: u64, end: u64) -> Option<Region> {
        self.0.get(self.position(start)).copied().filter(|region| region.start < end)
    }

    /// Add one. False, and nothing's added, if it's empty or part of it is
    /// taken.
    pub fn add(&mut self, region: Region) -> bool {
        if region.start >= region.end || self.first_in(region.start, region.end).is_some() {
            return false;
        }
        self.0.insert(self.position(region.start), region);
        true
    }

    /// Take out the one that starts at `start`.
    pub fn remove(&mut self, start: u64) {
        self.0.retain(|region| region.start != start);
    }
}
