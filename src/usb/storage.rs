// ============================================================
// usb/storage.rs
// Sticks and other disks on USB. They take the commands of SCSI disks,
// each in a wrapper (the "Bulk-Only Transport" specification, 1.0): 31
// bytes to the device, then the data, then 13 bytes from it.
//
//   the wrapper and the commands   here, without touching a device, so
//                                  tests/usb.rs can play one
//   sending them                   xhci/sticks.rs, in the controller's
//                                  thread
//   `read`, `write`, `flush`       for everybody else: hands the thread a
//                                  request, and waits
//
// They're /dev/usb/sda, sda1 and so on, which programs can only read. What's
// written to them comes from src/fat.rs, for files in /usb.
// ============================================================

use super::xhci;
use crate::disk::SECTOR_SIZE;
use crate::error::Error;
use crate::partitions::Partition;
use crate::scheduler::{self, Channel, Wait};
use crate::time::uptime_nanos;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use spin::{Mutex, MutexGuard};
use x86_64::instructions::interrupts::without_interrupts;

// ---- The wrapper ----

pub const WRAPPER: usize = 31;
pub const STATUS: usize = 13;

/// `command`, wrapped to be sent: number `tag`, which answers with at most
/// `length` bytes, or with `gives` false takes so many.
pub fn wrap(tag: u32, length: u32, gives: bool, command: &[u8]) -> [u8; WRAPPER] {
    let mut wrapper = [0; WRAPPER];
    wrapper[..4].copy_from_slice(b"USBC");
    wrapper[4..8].copy_from_slice(&tag.to_le_bytes());
    wrapper[8..12].copy_from_slice(&length.to_le_bytes());
    // Its data comes to us. Without any that's not to be said: VirtualBox's
    // stick would send an empty packet for it.
    wrapper[12] = if length > 0 && gives { 0x80 } else { 0 };
    wrapper[14] = command.len() as u8;
    wrapper[15..15 + command.len()].copy_from_slice(command);
    wrapper
}

/// Whether command `tag` worked, from its status. None if that's not its
/// status: the device has lost its place.
pub fn worked(tag: u32, status: &[u8]) -> Option<bool> {
    let right = status.len() == STATUS && status.starts_with(b"USBS") && status[4..8] == tag.to_le_bytes();
    match status.get(12) {
        Some(0) if right => Some(true),
        Some(1) if right => Some(false),
        _ => None,
    }
}

// ---- The commands ----

pub const ARE_YOU_READY: [u8; 6] = [0; 6];
pub const WHAT_WENT_WRONG: [u8; 6] = [0x03, 0, 0, 0, SENSE as u8, 0];
pub const SENSE: usize = 18;
pub const WHAT_ARE_YOU: [u8; 6] = [0x12, 0, 0, 0, INQUIRY as u8, 0];
pub const INQUIRY: usize = 36;
pub const HOW_LARGE: [u8; 10] = [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0];
pub const CAPACITY: usize = 8;
/// For those of 2 TiB and more.
pub const HOW_VERY_LARGE: [u8; 16] = [0x9E, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, LONG_CAPACITY as u8, 0, 0];
pub const LONG_CAPACITY: usize = 32;

/// Store for good what it still has in its own memory.
pub const KEEP_IT: [u8; 10] = [0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// Read `count` sectors from `first` on, or write them. In the short way,
/// which all of them know, where that will do.
pub fn sectors_command(first: u64, count: u16, write: bool) -> ([u8; 16], usize) {
    let mut command = [0; 16];
    if first + count as u64 <= 1 << 32 {
        command[0] = if write { 0x2A } else { 0x28 };
        command[2..6].copy_from_slice(&(first as u32).to_be_bytes());
        command[7..9].copy_from_slice(&count.to_be_bytes());
        (command, 10)
    } else {
        command[0] = if write { 0x8A } else { 0x88 };
        command[2..10].copy_from_slice(&first.to_be_bytes());
        command[10..14].copy_from_slice(&(count as u32).to_be_bytes());
        (command, 16)
    }
}

/// How many sectors there are, and how long they are. None if it's so many
/// that it has to be asked the long way.
pub fn capacity(answer: &[u8; CAPACITY]) -> Option<(u64, u32)> {
    let [last, length] = [0, 4].map(|at| u32::from_be_bytes(answer[at..at + 4].try_into().unwrap()));
    (last != u32::MAX).then_some((last as u64 + 1, length))
}

pub fn long_capacity(answer: &[u8; LONG_CAPACITY]) -> (u64, u32) {
    let last = u64::from_be_bytes(answer[..8].try_into().unwrap());
    (last.saturating_add(1), u32::from_be_bytes(answer[8..12].try_into().unwrap()))
}

/// Why a command didn't work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// It has something to say first (that it's new, or was reset), or is
    /// still starting: ask again.
    NotYet,
    /// There's nothing in it, like a card reader without a card.
    Empty,
    /// What was in it has been changed.
    Changed,
    /// It can't be written to: a switch on it says so, or it's worn out.
    Protected,
    /// Its own words for it: key, code and more.
    Other(u8, u8, u8),
}

pub fn trouble(sense: &[u8; SENSE]) -> Trouble {
    // (Older and newer ones have it in different places.)
    let (key, code, more) = if sense[0] & 0x7F >= 0x72 { (sense[1], sense[2], sense[3]) } else { (sense[2], sense[12], sense[13]) };
    match (key & 0xF, code) {
        (2 | 6, 0x3A) => Trouble::Empty,
        (6, 0x28) => Trouble::Changed,
        (0 | 6, _) | (2, 0x04) => Trouble::NotYet,
        (7, _) => Trouble::Protected,
        (key, _) => Trouble::Other(key, code, more),
    }
}

// ---- The disks there are ----

#[derive(Clone)]
pub struct Disk {
    /// Never given to another one.
    pub id: u32,
    /// Its place among the names: 0 for sda.
    pub letter: usize,
    pub controller: usize,
    pub port: usize,
    /// What the device said it is, to know it again.
    pub text: String,
    pub sectors: u64,
    pub partitions: Vec<Partition>,
    /// It knows the command to store everything for good.
    pub keeps: bool,
}

/// Only with interrupts off, as `super::LIST`.
static DISKS: Mutex<Vec<Disk>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
const LETTERS: usize = 26;

pub fn disks() -> Vec<Disk> {
    without_interrupts(|| DISKS.lock().clone())
}

fn sectors_of(id: u32) -> Option<(usize, u64)> {
    without_interrupts(|| DISKS.lock().iter().find(|disk| disk.id == id).map(|disk| (disk.controller, disk.sectors)))
}

/// Add a disk, after the machine's own. None if there are too many.
pub fn add(controller: usize, port: usize, text: String, sectors: u64) -> Option<Disk> {
    let own = crate::disk::all().iter().filter(|disk| matches!(disk.drive, crate::disk::Drive::Sata(_))).count();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    without_interrupts(|| {
        let mut disks = DISKS.lock();
        let letter = (own..LETTERS).find(|letter| disks.iter().all(|disk| disk.letter != *letter))?;
        let disk = Disk { id, letter, controller, port, text, sectors, partitions: Vec::new(), keeps: true };
        disks.push(disk.clone());
        Some(disk)
    })
}

/// Change the one with this number.
pub fn update(id: u32, change: impl FnOnce(&mut Disk)) {
    without_interrupts(|| DISKS.lock().iter_mut().find(|disk| disk.id == id).map(change));
}

/// Take away those on a controller, or on one of its ports, and give them.
pub fn remove(controller: usize, port: Option<usize>) -> Vec<Disk> {
    without_interrupts(|| DISKS.lock().extract_if(.., |disk| disk.controller == controller && port.is_none_or(|port| disk.port == port)).collect())
}

/// One of them, or one of its partitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    id: u32,
    start: u64,
    sectors: u64,
    /// For `stat`: as Linux numbers them, 16 for each disk.
    pub minor: u64,
}

impl Disk {
    pub fn name(&self) -> String {
        alloc::format!("sd{}", (b'a' + self.letter as u8) as char)
    }

    /// Everything on it that has a name.
    pub fn places(&self) -> Vec<(String, Place)> {
        let place = |number: u32, start, sectors| Place { id: self.id, start, sectors, minor: (self.letter * 16) as u64 + number as u64 };
        let mut places = alloc::vec![(self.name(), place(0, 0, self.sectors))];
        places.extend(self.partitions.iter().map(|p| (alloc::format!("{}{}", self.name(), p.number), place(p.number, p.start, p.sectors))));
        places
    }
}

impl Place {
    pub fn bytes(&self) -> u64 {
        self.sectors * SECTOR_SIZE as u64
    }

    /// Read from `offset` bytes into it on. Fewer at its end, and 0 there.
    pub fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        let count = self.bytes().saturating_sub(offset).min(buffer.len() as u64) as usize;
        read(self.id, self.start * SECTOR_SIZE as u64 + offset, &mut buffer[..count])?;
        Ok(count)
    }

    /// Write all of `data` from `offset` bytes into it on. It has to fit.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        if offset.checked_add(data.len() as u64).is_none_or(|end| end > self.bytes()) {
            return Err(Error::DeviceFailed);
        }
        write(self.id, self.start * SECTOR_SIZE as u64 + offset, data)
    }

    /// Have the stick store for good what's been written.
    pub fn flush(&self) -> Result<(), Error> {
        flush(self.id)
    }
}

// ---- One with Velora's own files, for src/disk.rs ----

/// Its place among the names.
pub fn letter(id: u32) -> usize {
    without_interrupts(|| DISKS.lock().iter().find(|disk| disk.id == id).map_or(0, |disk| disk.letter))
}

pub fn read_sectors(id: u32, first: u64, buffers: &mut [&mut [u8]]) -> Result<(), Error> {
    let mut at = first * SECTOR_SIZE as u64;
    let mut left: usize = buffers.iter().map(|buffer| buffer.len()).sum();
    for buffer in buffers {
        // One command for all of them, as far as they fit.
        read_more(id, at, buffer, left)?;
        at += buffer.len() as u64;
        left -= buffer.len();
    }
    Ok(())
}

/// As many as fit go in one command: sticks take long for each.
pub fn write_sectors(id: u32, mut first: u64, buffers: &[&[u8]]) -> Result<(), Error> {
    let (controller, sectors) = sectors_of(id).ok_or(Error::DeviceFailed)?;
    let mut left: usize = buffers.iter().map(|buffer| buffer.len()).sum::<usize>() / SECTOR_SIZE;
    if first.checked_add(left as u64).is_none_or(|end| end > sectors) {
        return Err(Error::DeviceFailed);
    }
    let mut buffers = buffers.iter();
    let mut data: &[u8] = &[];
    while left > 0 {
        let count = left.min(MOST);
        let mut held = my_turn(controller);
        *held = None;
        let mut done = 0;
        while done < count * SECTOR_SIZE {
            if data.is_empty() {
                data = buffers.next().ok_or(Error::DeviceFailed)?;
            }
            let (now, later) = data.split_at(data.len().min(count * SECTOR_SIZE - done));
            unsafe { core::ptr::copy_nonoverlapping(now.as_ptr(), xhci::sectors_at(controller).add(done), now.len()) };
            done += now.len();
            data = later;
        }
        let request = Request { id, what: What::Write, first, count: count as u16 };
        ask(controller, request)?;
        *held = Some(request);
        first += count as u64;
        left -= count;
    }
    Ok(())
}

pub fn flush(id: u32) -> Result<(), Error> {
    let (controller, _) = sectors_of(id).ok_or(Error::DeviceFailed)?;
    // (That leaves the buffer as it is.)
    let _turn = my_turn(controller);
    ask(controller, Request { id, what: What::Flush, first: 0, count: 0 })
}

// ---- Reading and writing them ----

/// The most sectors in one command. It's what one entry of a ring can
/// carry: 64 KiB.
pub const MOST: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum What {
    Read,
    Write,
    Flush,
}

#[derive(Clone, Copy)]
pub struct Request {
    pub id: u32,
    pub what: What,
    pub first: u64,
    pub count: u16,
}

enum State {
    Nothing,
    Asked(Request),
    /// The controller's thread has it, and will certainly answer.
    Taken,
    Answered(Result<(), Error>),
}

/// What the thread and those who read hand each other.
pub struct Exchange {
    state: Mutex<State>,
    /// Whoever has this may ask. What's in the buffer: which disk, from
    /// which sector on, and how many.
    turn: Mutex<Option<Request>>,
}

static EXCHANGES: [Exchange; xhci::MOST] =
    [const { Exchange { state: Mutex::new(State::Nothing), turn: Mutex::new(None) } }; xhci::MOST];

const CHECK: u64 = 200_000_000;

fn channel(controller: usize) -> Channel {
    0x05B1 << 48 | controller as Channel
}

fn with_state<T>(controller: usize, change: impl FnOnce(&mut State) -> T) -> T {
    without_interrupts(|| change(&mut EXCHANGES[controller].state.lock()))
}

/// For the thread: what's asked of it.
pub fn take(controller: usize) -> Option<Request> {
    with_state(controller, |state| match *state {
        State::Asked(request) => {
            *state = State::Taken;
            Some(request)
        }
        _ => None,
    })
}

/// For the thread: it's done, if it was asked for something.
pub fn answer(controller: usize, result: Result<(), Error>) {
    with_state(controller, |state| {
        if matches!(state, State::Taken) {
            *state = State::Answered(result);
        }
    });
    scheduler::wake(channel(controller));
}

fn my_turn(controller: usize) -> MutexGuard<'static, Option<Request>> {
    loop {
        if let Some(turn) = EXCHANGES[controller].turn.try_lock() {
            return turn;
        }
        scheduler::yield_now();
    }
}

/// Have the thread fill its buffer, or write what's there.
fn ask(controller: usize, request: Request) -> Result<(), Error> {
    with_state(controller, |state| *state = State::Asked(request));
    xhci::wake(controller);
    loop {
        let wait = Wait::new(&[channel(controller)], Some(uptime_nanos() + CHECK));
        let there = sectors_of(request.id).is_some();
        let result = with_state(controller, |state| match *state {
            State::Answered(result) => Some(result),
            // The thread may have ended, if the disk is gone.
            State::Asked(_) if !there => Some(Err(Error::DeviceFailed)),
            _ => None,
        });
        if let Some(result) = result {
            with_state(controller, |state| *state = State::Nothing);
            return result;
        }
        wait.sleep();
    }
}

/// Read from byte `at` of disk `id` on. DeviceFailed if it's been pulled
/// out, or that isn't all on it.
fn read(id: u32, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
    let count = buffer.len();
    read_more(id, at, buffer, count)
}

/// The same, when `coming` bytes from there on will be read.
fn read_more(id: u32, mut at: u64, mut buffer: &mut [u8], mut coming: usize) -> Result<(), Error> {
    const SECTOR: u64 = SECTOR_SIZE as u64;
    let (controller, sectors) = sectors_of(id).ok_or(Error::DeviceFailed)?;
    if at.checked_add(buffer.len() as u64).is_none_or(|end| end > sectors * SECTOR) {
        return Err(Error::DeviceFailed);
    }
    while !buffer.is_empty() {
        let mut held = my_turn(controller);
        let (first, within) = (at / SECTOR, (at % SECTOR) as usize);
        let there = |held: &Request| held.id == id && (held.first..held.first + held.count as u64).contains(&first);
        let request = match *held {
            Some(held) if there(&held) && sectors_of(id).is_some() => held,
            before => {
                // Going on where the last one ended, there will be more.
                let goes_on = before.is_some_and(|before| before.id == id && before.first + before.count as u64 == first);
                let wanted = if goes_on { MOST } else { (within + coming).div_ceil(SECTOR_SIZE).next_multiple_of(8) };
                let request = Request { id, what: What::Read, first, count: (wanted.min(MOST) as u64).min(sectors - first) as u16 };
                *held = None;
                ask(controller, request)?;
                *held = Some(request);
                request
            }
        };
        let from = (first - request.first) as usize * SECTOR_SIZE + within;
        let count = (request.count as usize * SECTOR_SIZE - from).min(buffer.len());
        let (now, later) = core::mem::take(&mut buffer).split_at_mut(count);
        unsafe { core::ptr::copy_nonoverlapping(xhci::sectors_at(controller).add(from), now.as_mut_ptr(), count) };
        at += count as u64;
        coming -= count;
        buffer = later;
    }
    Ok(())
}

/// Write to disk `id` from byte `at` on. DeviceFailed as for `read`,
/// ReadOnly if it's protected. If it fails, some of it may be written.
fn write(id: u32, mut at: u64, mut data: &[u8]) -> Result<(), Error> {
    const SECTOR: u64 = SECTOR_SIZE as u64;
    let (controller, sectors) = sectors_of(id).ok_or(Error::DeviceFailed)?;
    if at.checked_add(data.len() as u64).is_none_or(|end| end > sectors * SECTOR) {
        return Err(Error::DeviceFailed);
    }
    while !data.is_empty() {
        let mut held = my_turn(controller);
        *held = None;
        let (first, within) = (at / SECTOR, (at % SECTOR) as usize);
        // A part of a sector: the rest of it stays as it is.
        let part = within != 0 || data.len() < SECTOR_SIZE;
        let count = if part { 1 } else { (data.len() / SECTOR_SIZE).min(MOST) };
        let mut request = Request { id, what: What::Read, first, count: count as u16 };
        if part {
            ask(controller, request)?;
        }
        let (now, later) = data.split_at(data.len().min(count * SECTOR_SIZE - within));
        unsafe { core::ptr::copy_nonoverlapping(now.as_ptr(), xhci::sectors_at(controller).add(within), now.len()) };
        request.what = What::Write;
        ask(controller, request)?;
        // What's in the buffer is what's there now.
        *held = Some(request);
        at += now.len() as u64;
        data = later;
    }
    Ok(())
}
