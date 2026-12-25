// ============================================================
// tests/fat.rs
// Volumes in memory, made here byte by byte, right and wrong. See
// src/fat.rs.
// ============================================================

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(velora_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use spin::Mutex;
use velora_os::error::Error;
use velora_os::fat::{self, Kind, Source, Volume};
use velora_os::memory::{self, GlobalFrameAllocator};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    velora_os::init();
    let offset = VirtAddr::new(boot_info.physical_memory_offset);
    memory::set_physical_memory_offset(offset);
    let mut mapper = unsafe { memory::init(offset) };
    unsafe { memory::init_frame_allocator(&boot_info.memory_map) };
    velora_os::allocator::init_heap(&mut mapper, &mut GlobalFrameAllocator).expect("heap initialization failed");
    test_main();
    loop {}
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    velora_os::test_panic_handler(info)
}

const SECTOR: usize = 512;

/// A volume in memory, and how many more writes go well.
struct Memory(Mutex<(Vec<u8>, usize)>);

impl Memory {
    fn new(bytes: &[u8]) -> Memory {
        Memory(Mutex::new((bytes.to_vec(), usize::MAX)))
    }
    fn open(&self) -> Option<Volume<&Memory>> {
        let size = self.0.lock().0.len() as u64;
        fat::open(self, size).unwrap()
    }
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().0.clone()
    }
}

impl Source for &Memory {
    fn read(&self, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let at = usize::try_from(at).map_err(|_| Error::DeviceFailed)?;
        let end = at.checked_add(buffer.len()).ok_or(Error::DeviceFailed)?;
        buffer.copy_from_slice(self.0.lock().0.get(at..end).ok_or(Error::DeviceFailed)?);
        Ok(())
    }
    fn write(&self, at: u64, data: &[u8]) -> Result<(), Error> {
        let mut memory = self.0.lock();
        memory.1 = memory.1.checked_sub(1).ok_or(Error::DeviceFailed)?;
        let at = usize::try_from(at).map_err(|_| Error::DeviceFailed)?;
        memory.0.get_mut(at..at + data.len()).ok_or(Error::DeviceFailed)?.copy_from_slice(data);
        Ok(())
    }
    fn flush(&self) -> Result<(), Error> {
        Ok(())
    }
}

fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

/// What's in cluster `n`: its number, over and over.
fn cluster(n: u8) -> Vec<u8> {
    vec![n; SECTOR]
}

/// FAT12: sector 0, the table (1), the root directory (2), then clusters of
/// one sector from 3 on. In it: `A.TXT` (clusters 2, 4, 3), `sub` (5) with
/// `A long name.text` (6).
fn fat12() -> Vec<u8> {
    let mut v = vec![0u8; 20 * SECTOR];
    put(&mut v, 0, &[0xEB, 0x3C, 0x90]);
    put(&mut v, 11, &[0, 2, 1, 1, 0, 1, 16, 0, 20, 0, 0xF8, 1, 0]);
    put(&mut v, 510, &[0x55, 0xAA]);
    let mut entry = |n: usize, value: u16| {
        let at = SECTOR + n * 3 / 2;
        let (value, mask) = if n % 2 == 0 { (value, 0xF000) } else { (value << 4, 0x000F) };
        let before = u16::from_le_bytes([v[at], v[at + 1]]);
        put(&mut v, at, &(before & mask | value).to_le_bytes());
    };
    for (n, next) in [(0, 0xFF8), (1, 0xFFF), (2, 4), (4, 3), (3, 0xFFF), (5, 0xFFF), (6, 0xFFF)] {
        entry(n, next);
    }
    let file = |name: &[u8; 11], kind: u8, first: u8, size: u32| {
        let mut entry = [0u8; 32];
        put(&mut entry, 0, name);
        entry[11] = kind;
        put(&mut entry, 22, &[0x5A, 0x76, 0x98, 0x5D]); // 2026-12-24 14:50:52
        entry[26] = first;
        put(&mut entry, 28, &size.to_le_bytes());
        entry
    };
    put(&mut v, 2 * SECTOR, &file(b"VOLUME     ", 0x08, 0, 0));
    put(&mut v, 2 * SECTOR + 32, &file(b"A       TXT", 0x20, 2, 1100));
    put(&mut v, 2 * SECTOR + 64, &file(b"\xE5ONE    TXT", 0x20, 7, 5));
    let mut sub = file(b"SUB        ", 0x10, 5, 0);
    sub[12] = 0x08; // in small letters
    put(&mut v, 2 * SECTOR + 96, &sub);
    let data = |n: usize| (n + 1) * SECTOR;
    for n in [2, 3, 4, 6] {
        put(&mut v, data(n), &cluster(n as u8));
    }
    let short = b"ALONGN~1TEX";
    let sum = short.iter().fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte));
    let units: Vec<u16> = "A long name.text\0".encode_utf16().chain(core::iter::repeat_n(0xFFFF, 9)).collect();
    for (i, piece) in [2u8, 1].into_iter().enumerate() {
        let mut entry = [0u8; 32];
        (entry[0], entry[11], entry[13]) = (piece | if i == 0 { 0x40 } else { 0 }, 0x0F, sum);
        for (unit, at) in units[(piece as usize - 1) * 13..].iter().zip([1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]) {
            put(&mut entry, at, &unit.to_le_bytes());
        }
        put(&mut v, data(5) + 64 + i * 32, &entry);
    }
    put(&mut v, data(5), &file(b".          ", 0x10, 5, 0));
    put(&mut v, data(5) + 32, &file(b"..         ", 0x10, 0, 0));
    put(&mut v, data(5) + 128, &file(short, 0x20, 6, 10));
    v
}

/// exFAT: the table in sector 1, clusters of a sector from 2 on, the root
/// in cluster 2. In it: `Row.bin` (3 and 4, in a row, of which 600 bytes
/// were written), `chain.bin` (5, 7), and `Dir` (6), which is empty.
fn exfat() -> Vec<u8> {
    let mut v = vec![0u8; 16 * SECTOR];
    // What's needed to write: clusters 9 and 10 have which are used, and
    // the capital letters.
    put(&mut v, 3, b"EXFAT   ");
    for (at, value) in [(80, 1u32), (84, 1), (88, 2), (92, 14), (96, 2)] {
        put(&mut v, at, &value.to_le_bytes());
    }
    (v[108], v[109], v[110]) = (9, 0, 1);
    put(&mut v, 510, &[0x55, 0xAA]);
    for (n, next) in [(2usize, 8u32), (8, u32::MAX), (5, 7), (7, u32::MAX), (6, u32::MAX), (9, u32::MAX), (10, u32::MAX)] {
        put(&mut v, SECTOR + n * 4, &next.to_le_bytes());
    }
    let mut entries = Vec::new();
    for (name, kind, flags, first, written, size) in
        [("Row.bin", 0x20u8, 3u8, 3u8, 600u64, 1000u64), ("chain.bin", 0x20, 1, 5, 700, 700), ("Dir", 0x10, 1, 6, 512, 512)]
    {
        let mut file = [0u8; 32];
        (file[0], file[1], file[4]) = (0x85, 2, kind);
        put(&mut file, 12, &[0x5A, 0x76, 0x98, 0x5D]);
        file[23] = 0x84; // an hour ahead of UTC
        let mut stream = [0u8; 32];
        (stream[0], stream[1], stream[3], stream[20]) = (0xC0, flags, name.len() as u8, first);
        put(&mut stream, 8, &written.to_le_bytes());
        put(&mut stream, 24, &size.to_le_bytes());
        let mut text = [0u8; 32];
        text[0] = 0xC1;
        for (i, unit) in name.encode_utf16().enumerate() {
            put(&mut text, 2 + i * 2, &unit.to_le_bytes());
        }
        entries.extend([file, stream, text].concat());
        // One that was removed.
        entries.extend([0x05; 32]);
        entries.extend([0x05; 64]);
    }
    for (kind, first, size) in [(0x81u8, 9u8, 2u32), (0x82, 10, 256)] {
        let mut entry = [0u8; 32];
        (entry[0], entry[20]) = (kind, first);
        put(&mut entry, 24, &size.to_le_bytes());
        entries.extend(entry);
    }
    put(&mut v, 9 * SECTOR, &[0xFF, 0x01]);
    for unit in 0..128u8 {
        v[10 * SECTOR + unit as usize * 2] = unit.to_ascii_uppercase();
    }
    let (first, second) = entries.split_at(SECTOR);
    let data = |n: usize| n * SECTOR;
    put(&mut v, data(2), first);
    put(&mut v, data(8), second);
    for n in [3, 4, 5, 7] {
        put(&mut v, data(n), &cluster(n as u8));
    }
    v
}

/// Everything on it: each path, and what's in it, up to 8 KiB. Any error is
/// left out, and so is what's too deep.
fn everything(bytes: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    let memory = Memory::new(bytes);
    let mut volume = memory.open()?;
    let mut found = Vec::new();
    let mut directories = vec![(String::new(), 0)];
    while let Some((path, depth)) = directories.pop() {
        let mut names = Vec::new();
        let Ok(directory) = volume.find(parts(&path)) else { continue };
        let _ = volume.list(&directory.item, |name, item| {
            names.push((alloc::format!("{path}/{name}"), item.is_dir));
            names.len() < 40
        });
        for (path, is_dir) in names {
            if is_dir {
                if depth < 2 && directories.len() < 20 {
                    directories.push((path, depth + 1));
                }
            } else if let Ok(data) = contents(&mut volume, &path) {
                found.push((path, data));
            }
        }
    }
    Some(found)
}

fn parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

fn contents(volume: &mut Volume<&Memory>, path: &str) -> Result<Vec<u8>, Error> {
    let found = volume.find(parts(path))?;
    let file = volume.open(&found);
    let mut data = vec![0xEE; 8192];
    let count = volume.read(file, 0, &mut data);
    volume.close(file)?;
    data.truncate(count?);
    Ok(data)
}

fn look(bytes: &[u8], path: &str) -> Result<fat::Item, Error> {
    Memory::new(bytes).open().unwrap().find(parts(path)).map(|found| found.item)
}

#[test_case]
fn reads_fat() {
    let bytes = fat12();
    let memory = Memory::new(&bytes);
    let mut volume = memory.open().unwrap();
    assert_eq!(volume.kind, Kind::Fat12);
    let a = [cluster(2), cluster(4), cluster(3)[..76].to_vec()].concat();
    let found = everything(&bytes).unwrap();
    assert_eq!(found, [(String::from("/A.TXT"), a.clone()), (String::from("/sub/A long name.text"), vec![6; 10])]);
    assert_eq!(look(&bytes, "SUB/a LONG name.TEXT").unwrap().size, 10);
    assert_eq!(look(&bytes, "a.txt").unwrap().modified, 1_798_123_852);
    assert_eq!(look(&bytes, "ONE.TXT"), Err(Error::NotFound));
    assert_eq!(look(&bytes, "a.txt/b"), Err(Error::NotADirectory));
    // From anywhere, as much as there is.
    let found = volume.find(parts("a.txt")).unwrap();
    let file = volume.open(&found);
    for (at, length) in [(1000, 200), (0, 1), (511, 2), (600, 500), (1099, 1), (1100, 5), (u64::MAX, 5), (3, 1024)] {
        let mut buffer = vec![0; length];
        let count = volume.read(file, at, &mut buffer).unwrap();
        let from = at.min(1100) as usize;
        assert_eq!(buffer[..count], a[from..(from + length).min(1100)]);
    }
}

#[test_case]
fn reads_exfat() {
    let bytes = exfat();
    assert_eq!(Memory::new(&bytes).open().unwrap().kind, Kind::ExFat);
    let row = [cluster(3), cluster(4)[..88].to_vec(), vec![0; 400]].concat();
    let chain = [cluster(5), cluster(7)[..188].to_vec()].concat();
    assert_eq!(everything(&bytes).unwrap(), [(String::from("/Row.bin"), row), (String::from("/chain.bin"), chain)]);
    assert_eq!(look(&bytes, "ROW.BIN").unwrap().modified, 1_798_123_852 - 3600);
    assert!(look(&bytes, "dir").unwrap().is_dir);
}

#[test_case]
fn what_is_no_volume_is_none() {
    for bytes in [vec![0u8; 5000], vec![0xFF; 5000], Vec::new(), vec![0x55; 100]] {
        assert!(Memory::new(&bytes).open().is_none());
    }
    // One that goes on past the end of its disk.
    for bytes in [fat12(), exfat()] {
        assert!(Memory::new(&bytes[..bytes.len() - 1]).open().is_none());
    }
}

#[test_case]
fn a_table_that_goes_round_comes_to_an_end() {
    let mut bytes = fat12();
    // `sub`'s cluster is followed by itself, and is full.
    let before = bytes[SECTOR + 7] & 0x0F;
    put(&mut bytes, SECTOR + 7, &[before | 0x50, 0]);
    for entry in bytes[6 * SECTOR..7 * SECTOR].chunks_mut(32) {
        entry[0] = 0xE5;
    }
    assert_eq!(look(&bytes, "sub/x"), Err(Error::DeviceFailed));
    // A file that says it's longer than its clusters.
    let mut bytes = fat12();
    put(&mut bytes, 2 * SECTOR + 32 + 28, &u32::MAX.to_le_bytes());
    let memory = Memory::new(&bytes);
    let mut volume = memory.open().unwrap();
    let found = volume.find(parts("a.txt")).unwrap();
    let file = volume.open(&found);
    assert_eq!(volume.read(file, 1000, &mut [0; 1000]), Err(Error::DeviceFailed));
    assert_eq!(volume.read(file, 1000, &mut [0; 500]), Ok(500));
}

/// Every byte that says how it's laid out, changed in many ways: something
/// comes of it, and soon.
fn change_every_byte(good: Vec<u8>, places: &[core::ops::Range<usize>]) {
    let mut readable = 0;
    for at in places.iter().cloned().flatten() {
        for value in [0, 1, 2, 5, 6, 0x0F, 0x10, 0x20, 0x7F, 0x80, 0x85, 0xC0, 0xC1, 0xE5, 0xFF, good[at] ^ 1, good[at].wrapping_add(1)] {
            let mut bad = good.clone();
            bad[at] = value;
            readable += everything(&bad).is_some() as u32;
            meddle(&Memory::new(&bad));
        }
    }
    assert!(readable > 100);
}

#[test_case]
fn survives_damaged_fat() {
    change_every_byte(fat12(), &[0..64, 510..512, SECTOR..SECTOR + 12, 2 * SECTOR..2 * SECTOR + 160, 6 * SECTOR..6 * SECTOR + 192]);
}

#[test_case]
fn survives_damaged_exfat() {
    change_every_byte(exfat(), &[0..112, 510..512, SECTOR..SECTOR + 40, 2 * SECTOR..3 * SECTOR, 8 * SECTOR..8 * SECTOR + 96]);
}

/// Try to change everything about a volume, whatever comes of it.
fn meddle(memory: &Memory) {
    let Some(mut volume) = memory.open() else { return };
    let _ = volume.usage();
    let root = volume.find(parts("")).unwrap();
    let _ = volume.create(&root, "a new directory", true, NOW);
    for name in ["a.txt", "Row.bin", "chain.bin", "new"] {
        let Ok(found) = volume.find_in(&root, name).or_else(|_| volume.create(&root, name, false, NOW)) else { continue };
        let file = volume.open(&found);
        let _ = volume.write(file, 900, &[1; 700], NOW);
        let _ = volume.set_size(file, 10, NOW);
        let _ = volume.close(file);
        let _ = volume.rename(&found, &root, "b", None);
    }
    for name in ["b", "sub", "Dir"] {
        if let Ok(found) = volume.find_in(&root, name) {
            let _ = volume.remove(&found);
        }
    }
    let _ = volume.flush();
}

const NOW: i64 = 1_800_000_000;

fn write(volume: &mut Volume<&Memory>, path: &str, at: u64, data: &[u8]) -> Result<usize, Error> {
    let found = volume.find(parts(path))?;
    let file = volume.open(&found);
    let count = volume.write(file, at, data, NOW);
    volume.close(file)?;
    count
}

/// The same on both kinds, looked at again afterwards.
fn on_both(act: impl Fn(&mut Volume<&Memory>), check: impl Fn(&mut Volume<&Memory>)) {
    for bytes in [fat12(), exfat()] {
        let memory = Memory::new(&bytes);
        let mut volume = memory.open().unwrap();
        act(&mut volume);
        check(&mut volume);
        volume.flush().unwrap();
        check(&mut Memory::new(&memory.bytes()).open().unwrap());
    }
}

#[test_case]
fn makes_and_writes_files() {
    let name = "Été, a long name.jpeg";
    on_both(
        |volume| {
            let root = volume.find(parts("")).unwrap();
            volume.create(&root, name, false, NOW).unwrap();
            assert_eq!(write(volume, name, 0, &[7; 600]), Ok(600));
            // Further on: what's between is zeros.
            assert_eq!(write(volume, name, 1000, &[8; 100]), Ok(100));
            assert_eq!(write(volume, name, 10, &[9; 5]), Ok(5));
        },
        |volume| {
            let wanted = [vec![7; 10], vec![9; 5], vec![7; 585], vec![0; 400], vec![8; 100]].concat();
            assert!(contents(volume, name) == Ok(wanted));
            assert_eq!(volume.find(parts("éTÉ, A LONG NAME.JPEG")).unwrap().item.modified, NOW);
        },
    );
}

#[test_case]
fn gives_back_what_is_removed() {
    on_both(
        |volume| {
            let before = volume.usage().unwrap().free;
            let root = volume.find(parts("")).unwrap();
            let directory = volume.create(&root, "new", true, NOW).unwrap();
            volume.create(&directory, "f", false, NOW).unwrap();
            // All there is, and no more.
            let free = volume.usage().unwrap().free as usize * SECTOR;
            assert_eq!(write(volume, "new/f", 0, &vec![1; free + 5]), Ok(free));
            assert_eq!(write(volume, "new/f", free as u64, &[1]), Err(Error::DiskFull));
            assert_eq!(volume.remove(&directory), Err(Error::NotEmpty));
            // One that's open can be read until it's closed.
            let found = volume.find(parts("new/f")).unwrap();
            let file = volume.open(&found);
            volume.remove(&found).unwrap();
            assert_eq!(volume.read(file, 5, &mut [0; 10]), Ok(10));
            assert_eq!(volume.usage().unwrap().free, 0);
            volume.close(file).unwrap();
            volume.remove(&directory).unwrap();
            assert_eq!(volume.usage().unwrap().free, before);
        },
        |volume| assert!(volume.find(parts("new")).is_err()),
    );
}

#[test_case]
fn renames_and_moves() {
    on_both(
        |volume| {
            let root = volume.find(parts("")).unwrap();
            let one = volume.create(&root, "one", true, NOW).unwrap();
            let two = volume.create(&one, "two", true, NOW).unwrap();
            volume.create(&root, "file", false, NOW).unwrap();
            volume.create(&two, "Other", false, NOW).unwrap();
            write(volume, "file", 0, b"kept").unwrap();
            // Over another one, while it's open.
            let file = volume.find(parts("file")).unwrap();
            let open = volume.open(&file);
            let there = volume.find(parts("one/two/other")).unwrap();
            volume.rename(&file, &two, "Other", Some(&there)).unwrap();
            assert_eq!(volume.write(open, 4, b"!", NOW), Ok(1));
            volume.close(open).unwrap();
            assert_eq!(volume.rename(&one, &two, "x", None), Err(Error::InvalidArgument));
            // Only other capitals.
            let same = volume.find(parts("ONE")).unwrap();
            volume.rename(&one, &root, "ONE", Some(&same)).unwrap();
        },
        |volume| {
            assert_eq!(contents(volume, "one/two/other").unwrap(), b"kept!");
            assert_eq!(volume.find(parts("file")).err(), Some(Error::NotFound));
            let mut names = Vec::new();
            let root = volume.root();
            volume.list(&root, |name, _| {
                names.push(String::from(name));
                true
            }).unwrap();
            assert!(names.iter().any(|name| name == "ONE") && !names.iter().any(|name| name == "one"));
        },
    );
}

#[test_case]
fn refuses_names_that_would_do_harm() {
    let memory = Memory::new(&fat12());
    let mut volume = memory.open().unwrap();
    let root = volume.find(parts("")).unwrap();
    for name in ["", "a:b", "a*", "a?", "a\\b", "a\nb", "a.", "a ", "."] {
        assert_eq!(volume.create(&root, name, false, NOW).err(), Some(Error::InvalidArgument));
    }
    assert_eq!(volume.create(&root, &"x".repeat(256), false, NOW).err(), Some(Error::NameTooLong));
    // The short name of `A long name.text`: which one would be meant?
    let sub = volume.find(parts("sub")).unwrap();
    assert_eq!(volume.create(&sub, "alongn~1.tex", false, NOW).err(), Some(Error::AlreadyExists));
    assert_eq!(volume.find(parts("sub/a long name.text")).unwrap().item.size, 10);
}

#[test_case]
fn says_that_it_is_in_use_until_all_is_written() {
    for (bytes, at, bit) in [(fat12(), 37, 1), (exfat(), 106, 2)] {
        let memory = Memory::new(&bytes);
        let mut volume = memory.open().unwrap();
        let root = volume.find(parts("")).unwrap();
        // Only looking doesn't write.
        volume.usage().unwrap();
        volume.flush().unwrap();
        assert!(memory.bytes() == bytes);
        volume.create(&root, "new", false, NOW).unwrap();
        assert!(memory.bytes()[at] & bit != 0 && volume.is_changed());
        // It can't be written: that's told, and it stays marked.
        memory.0.lock().1 = 0;
        assert_eq!(volume.flush(), Err(Error::DeviceFailed));
        assert!(memory.bytes()[at] & bit != 0 && volume.is_changed());
        memory.0.lock().1 = usize::MAX;
        volume.flush().unwrap();
        assert!(memory.bytes()[at] & bit == 0 && !volume.is_changed());
        assert!(look(&memory.bytes(), "new").is_ok());
        // Marked before we came: it stays so.
        let mut marked = bytes.clone();
        marked[at] |= bit;
        let memory = Memory::new(&marked);
        let mut volume = memory.open().unwrap();
        volume.create(&root, "new", false, NOW).unwrap();
        volume.flush().unwrap();
        assert!(memory.bytes()[at] & bit != 0);
    }
}
