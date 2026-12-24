// ============================================================
// fat/entries.rs
// A directory's entries, for writing them: a file's name in pieces, and
// where it is, how long, and since when.
// ============================================================

use super::{number, Item, Kind, Place, ENTRY, FILE, IS_DIRECTORY, IS_LONG_NAME, NAME, STREAM};
use crate::error::Error;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;

pub type Entry = [u8; ENTRY];
pub type Short = [u8; 11];

/// What's changed gets this, for programs that make backups.
const IS_CHANGED: u8 = 0x20;
/// In exFAT's stream entry: it may have clusters, and they follow each
/// other without the table.
const MAY_HAVE_CLUSTERS: u8 = 1;
const IN_A_ROW: u8 = 2;

fn put(entry: &mut [u8], at: usize, value: u64, length: usize) {
    entry[at..at + length].copy_from_slice(&value.to_le_bytes()[..length]);
}

/// A name's units, if a file here may have it. Both kinds refuse the same
/// letters, and Windows can't open a name that ends in a dot or space.
pub fn units(name: &str) -> Result<Vec<u16>, Error> {
    let units: Vec<u16> = name.encode_utf16().collect();
    if units.len() > 255 {
        return Err(Error::NameTooLong);
    }
    let refused = |c: char| c < ' ' || matches!(c, '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|' | '\x7F');
    if units.is_empty() || name.contains(refused) || name.ends_with(['.', ' ']) {
        return Err(Error::InvalidArgument);
    }
    Ok(units)
}

/// A date and time as DOS had them: two-second steps from 1980 to 2107.
pub fn date(seconds: i64) -> (u16, u16) {
    const FIRST: i64 = 315_532_800;
    const LAST: i64 = 4_354_819_198;
    let seconds = seconds.clamp(FIRST, LAST) as u64;
    let (year, month, day) = crate::time::civil_from_days(seconds / 86_400);
    let (hour, minute, second) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
    (((year - 1980) << 9 | month << 5 | day) as u16, (hour << 11 | minute << 5 | second / 2) as u16)
}

/// The two entries that describe something, with FAT only the first: all
/// but its name.
pub fn new(kind: Kind, is_dir: bool, now: i64) -> [Entry; 2] {
    let (mut main, mut stream) = ([0; ENTRY], [0; ENTRY]);
    let (day, time) = date(now);
    let what = if is_dir { IS_DIRECTORY } else { IS_CHANGED };
    if kind == Kind::ExFat {
        (main[0], main[4], stream[0]) = (FILE, what, STREAM);
        for at in [8, 12, 16] {
            put(&mut main, at, time as u64, 2);
            put(&mut main, at + 2, day as u64, 2);
        }
        main[22..25].fill(0x80); // that's UTC
    } else {
        main[11] = what;
        put(&mut main, 14, time as u64, 2);
        put(&mut main, 16, day as u64, 2);
        put(&mut main, 18, day as u64, 2);
    }
    [main, stream]
}

/// Have them say what `item` is like.
pub fn describe(kind: Kind, [main, stream]: &mut [Entry; 2], item: &Item, now: Option<i64>) {
    let modified = (item.modified != 0).then(|| date(item.modified));
    if kind == Kind::ExFat {
        if let Some((day, time)) = modified {
            put(main, 12, time as u64, 2);
            put(main, 14, day as u64, 2);
            (main[21], main[23]) = (0, 0x80);
        }
        let (first, row, room) = match item.place {
            Place::Row(first, room) => (first, first != 0, room),
            Place::Chain(first) => (first, false, 0),
            Place::Fixed(..) => (0, false, 0),
        };
        stream[1] = MAY_HAVE_CLUSTERS | if row { IN_A_ROW } else { 0 };
        // A directory is as long as its clusters are, all of them written.
        let size = if item.is_dir { item.size.max(room) } else { item.size };
        put(stream, 8, if item.is_dir { size } else { item.written }, 8);
        put(stream, 20, first as u64, 4);
        put(stream, 24, size, 8);
    } else {
        if let Some((day, time)) = modified {
            put(main, 22, time as u64, 2);
            put(main, 24, day as u64, 2);
        }
        if let Some(now) = now {
            put(main, 18, date(now).0 as u64, 2);
        }
        let first = if let Place::Chain(first) = item.place { first } else { 0 };
        put(main, 26, first as u64 & 0xFFFF, 2);
        if kind == Kind::Fat32 {
            // (The top four bits aren't ours.)
            let high = number(main, 20, 2) & 0xF000 | first as u64 >> 16;
            put(main, 20, high, 2);
        }
        put(main, 28, if item.is_dir { 0 } else { item.size }, 4);
    }
    if !item.is_dir {
        main[if kind == Kind::ExFat { 4 } else { 11 }] |= IS_CHANGED;
    }
}

/// All the entries for something with this name, with FAT.
pub fn fat(units: &[u16], short: Short, exact: bool, main: &Entry) -> Vec<Entry> {
    let mut main = *main;
    main[..11].copy_from_slice(&short);
    main[12] = 0;
    let mut entries = Vec::new();
    if !exact {
        let sum = short.iter().fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte));
        // A zero after its end, and ones to fill the last piece.
        let pieces = units.len().div_ceil(13);
        let unit = |at: usize| units.get(at).copied().unwrap_or(if at == units.len() { 0 } else { 0xFFFF });
        for piece in (0..pieces).rev() {
            let mut entry = [0; ENTRY];
            entry[0] = piece as u8 + 1 | if piece + 1 == pieces { 0x40 } else { 0 };
            (entry[11], entry[13]) = (IS_LONG_NAME, sum);
            for (i, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().enumerate() {
                put(&mut entry, at, unit(piece * 13 + i) as u64, 2);
            }
            entries.push(entry);
        }
    }
    entries.push(main);
    entries
}

/// A short name for `name` that isn't one of `taken`, and whether it's the
/// name itself, so that no long one is needed. AlreadyExists if it is one of them.
pub fn short(name: &str, taken: &BTreeSet<Short>) -> Result<(Short, bool), Error> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "$%'-_@~`!(){}^#&".contains(c);
    let (front, after) = match name.rsplit_once('.') {
        Some((front, after)) if !front.is_empty() => (front, after),
        _ => (name, ""),
    };
    let mut lossy = false;
    let mut part = |text: &str, most: usize| -> Vec<u8> {
        let mut bytes = Vec::new();
        for c in text.chars() {
            if matches!(c, ' ' | '.') {
                lossy = true;
                continue;
            }
            lossy |= !allowed(c) || bytes.len() == most;
            if bytes.len() < most {
                bytes.push(if allowed(c) { c.to_ascii_uppercase() as u8 } else { b'_' });
            }
        }
        bytes
    };
    let (mut front, after) = (part(front, 8), part(after, 3));
    if front.is_empty() {
        (lossy, front) = (true, alloc::vec![b'_']);
    }
    let make = |front: &[u8], tail: &[u8]| {
        let mut short = [b' '; 11];
        let kept = front.len().min(8 - tail.len());
        short[..kept].copy_from_slice(&front[..kept]);
        short[kept..kept + tail.len()].copy_from_slice(tail);
        short[8..8 + after.len()].copy_from_slice(&after);
        short
    };
    let plain = make(&front, b"");
    if !lossy {
        // Something with another name has this as its short one, and both
        // would answer to it.
        if taken.contains(&plain) {
            return Err(Error::AlreadyExists);
        }
        return Ok((plain, !name.contains(|c: char| c.is_ascii_lowercase())));
    }
    let numbered = (1..1_000_000).map(|n| make(&front, alloc::format!("~{n}").as_bytes()));
    numbered.into_iter().find(|short| !taken.contains(short)).map(|short| (short, false)).ok_or(Error::DiskFull)
}

/// All the entries for something with this name, with exFAT. `capital` is
/// the volume's own idea of capital letters.
pub fn exfat(units: &[u16], [main, stream]: &[Entry; 2], capital: impl Fn(u16) -> u16) -> Vec<Entry> {
    let (mut main, mut stream) = (*main, *stream);
    let hash = units.iter().flat_map(|unit| capital(*unit).to_le_bytes()).fold(0u16, |sum, byte| sum.rotate_right(1).wrapping_add(byte as u16));
    stream[3] = units.len() as u8;
    put(&mut stream, 4, hash as u64, 2);
    main[1] = 1 + units.len().div_ceil(15) as u8;
    let mut entries = alloc::vec![main, stream];
    for piece in units.chunks(15) {
        let mut entry = [0; ENTRY];
        entry[0] = NAME;
        for (i, unit) in piece.iter().enumerate() {
            put(&mut entry, 2 + i * 2, *unit as u64, 2);
        }
        entries.push(entry);
    }
    sum(&mut entries);
    entries
}

/// Put the sum of an exFAT set where it belongs.
pub fn sum(entries: &mut [Entry]) {
    let bytes = entries.iter().flatten().enumerate().filter(|(at, _)| !matches!(at, 2 | 3));
    let sum = bytes.fold(0u16, |sum, (_, byte)| sum.rotate_right(1).wrapping_add(*byte as u16));
    put(&mut entries[0], 2, sum as u64, 2);
}
