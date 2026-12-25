// ext2fuzz: runs the kernel's ext2 driver (src/ext2.rs) on this machine, on
// a real disk image, doing random things to it and to a simple model of a
// filesystem in memory, and checking that they always agree, and that
// e2fsck finds nothing wrong with the image.
//
//   rustc -O --edition 2024 -o /tmp/ext2fuzz scripts/ext2fuzz.rs
//   mke2fs -q -t ext2 -b 1024 -O none,filetype,sparse_super,large_file x.img 8M
//   /tmp/ext2fuzz x.img SEED STEPS
//
// Needs e2fsck (e2fsprogs).

extern crate alloc;

#[path = "../src/error.rs"]
#[allow(dead_code)]
mod error;
#[path = "../src/ext2.rs"]
#[allow(dead_code, unused_imports)]
mod ext2;

use error::Error;
use ext2::*;
use std::collections::BTreeMap;
use std::os::unix::fs::FileExt;

struct Image {
    file: std::fs::File,
    clock: std::cell::Cell<i64>,
}

impl Device for Image {
    fn read(&mut self, sector: u64, buffers: &mut [&mut [u8]]) -> Result<()> {
        let mut at = sector * 512;
        for buffer in buffers {
            assert!(buffer.len() % 512 == 0);
            self.file.read_exact_at(buffer, at).map_err(|_| Error::DeviceFailed)?;
            at += buffer.len() as u64;
        }
        Ok(())
    }
    fn write(&mut self, sector: u64, buffers: &[&[u8]]) -> Result<()> {
        let mut at = sector * 512;
        for buffer in buffers {
            assert!(buffer.len() % 512 == 0);
            self.file.write_all_at(buffer, at).map_err(|_| Error::DeviceFailed)?;
            at += buffer.len() as u64;
        }
        Ok(())
    }
    fn store(&mut self) -> Result<()> {
        Ok(())
    }
    fn now(&self) -> Time {
        self.clock.set(self.clock.get() + 1);
        Time { seconds: 1_790_000_000 + self.clock.get(), nanos: (self.clock.get() * 7919 % 1_000_000_000) as u32 }
    }
}

struct Random(u64);
impl Random {
    fn next(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % limit
    }
}

/// The model: directories map names to inodes, by the driver's own numbers.
#[derive(Clone, Debug)]
enum Thing {
    File(BTreeMap<u64, Vec<u8>>, u64), // pages that aren't zeros, and the size
    Link(Vec<u8>),
    Device(u16, u64),
    Dir(BTreeMap<Vec<u8>, u32>),
}

struct Model {
    things: BTreeMap<u32, Thing>,
    /// Files without a name, still "open".
    open: Vec<u32>,
}

impl Model {
    fn dir(&mut self, number: u32) -> &mut BTreeMap<Vec<u8>, u32> {
        match self.things.get_mut(&number) {
            Some(Thing::Dir(names)) => names,
            other => panic!("{number} isn't a directory: {other:?}"),
        }
    }
    fn inside(&mut self, dir: u32, ancestor: u32) -> bool {
        if dir == ancestor {
            return true;
        }
        let below: Vec<u32> = self.dir(ancestor).values().copied().collect();
        below.into_iter().any(|n| matches!(self.things[&n], Thing::Dir(_)) && self.inside(dir, n))
    }
    fn is_dir(&self, number: u32) -> bool {
        matches!(self.things[&number], Thing::Dir(_))
    }
    fn names(&self, number: u32) -> usize {
        self.things.values().map(|t| match t {
            Thing::Dir(names) => names.values().filter(|&&n| n == number).count(),
            _ => 0,
        }).sum()
    }
}

fn e2fsck(path: &str, step: usize) {
    let out = std::process::Command::new("e2fsck").args(["-fn", path]).output().expect("e2fsck");
    if !out.status.success() {
        panic!("step {step}: e2fsck: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
}

fn read(v: &mut Volume<Image>, number: u32, page: u64, count: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; count * PAGE_SIZE];
    let mut pages: Vec<&mut [u8]> = bytes.chunks_mut(PAGE_SIZE).collect();
    v.read_pages(number, page, &mut pages).unwrap();
    bytes
}

fn compare(v: &mut Volume<Image>, m: &Model, step: usize) {
    for (&number, thing) in &m.things {
        let inode = v.inode(number).unwrap();
        let mut names = m.names(number);
        match thing {
            Thing::Dir(expected) => {
                let mut listed: Vec<(Vec<u8>, u32)> = v.list(number).unwrap().into_iter()
                    .inspect(|e| assert_eq!(e.kind, if e.name.starts_with(b".") { S_IFDIR } else { v.inode(e.inode).unwrap().kind() }))
                    .map(|e| (e.name, e.inode)).filter(|(n, _)| n != b"." && n != b"..").collect();
                listed.sort();
                let expected: Vec<(Vec<u8>, u32)> = expected.iter().map(|(n, &i)| (n.clone(), i)).collect();
                assert_eq!(listed, expected, "step {step}: directory {number}");
                names = if number == ROOT { 2 } else { names + 1 } + expected.iter().filter(|(_, n)| m.is_dir(*n)).count();
            }
            Thing::File(pages, size) => {
                assert_eq!(inode.size, *size, "step {step}: size of {number}");
                let mut wanted: Vec<u64> = pages.keys().copied().collect();
                wanted.extend([0, size / PAGE_SIZE as u64, size / 2 / PAGE_SIZE as u64]);
                for page in wanted {
                    let expected = pages.get(&page).cloned().unwrap_or(vec![0; PAGE_SIZE]);
                    assert!(read(v, number, page, 1) == expected, "step {step}: page {page} of {number}");
                }
            }
            Thing::Link(target) => assert_eq!(&v.read_link(number).unwrap(), target, "step {step}"),
            Thing::Device(mode, device) => assert_eq!((inode.mode, inode.device()), (*mode, *device), "step {step}"),
        }
        assert_eq!(inode.links as usize, names, "step {step}: names of {number}");
    }
}

/// Write as the page cache does: blocks first, then whole pages.
fn write(v: &mut Volume<Image>, m: &mut Model, number: u32, offset: u64, data: &[u8]) -> bool {
    if v.prepare_write(number, offset, offset + data.len() as u64).is_err() {
        return false; // full
    }
    let Some(Thing::File(pages, size)) = m.things.get_mut(&number) else { panic!() };
    let mut changed = Vec::new();
    for (i, byte) in data.iter().enumerate() {
        let at = offset + i as u64;
        let page = at / PAGE_SIZE as u64;
        pages.entry(page).or_insert_with(|| vec![0; PAGE_SIZE])[at as usize % PAGE_SIZE] = *byte;
        if changed.last() != Some(&page) {
            changed.push(page);
        }
    }
    *size = (*size).max(offset + data.len() as u64);
    let out: Vec<(u64, &[u8])> = changed.iter().map(|p| (*p, &pages[p][..])).collect();
    v.write_pages(number, &out).unwrap();
    true
}

fn truncate(v: &mut Volume<Image>, m: &mut Model, number: u32, to: u64) {
    let Some(Thing::File(pages, size)) = m.things.get_mut(&number) else { panic!() };
    let boundary = to / PAGE_SIZE as u64;
    pages.retain(|&p, _| p < to.div_ceil(PAGE_SIZE as u64));
    if to < *size {
        if let Some(page) = pages.get_mut(&boundary) {
            page[to as usize % PAGE_SIZE..].fill(0);
        }
    }
    *size = to;
    v.truncate(number, to).unwrap();
    if let Some(page) = pages.get(&boundary) {
        v.write_pages(number, &[(boundary, page)]).unwrap();
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (path, seed, steps) = (args[1].as_str(), args[2].parse::<u64>().unwrap(), args[3].parse::<usize>().unwrap());
    let open = || Image { file: std::fs::File::options().read(true).write(true).open(path).unwrap(), clock: std::cell::Cell::new(0) };
    let cache = if seed % 2 == 0 { 64 * 1024 } else { 2 * 1024 * 1024 };
    let mut v = Volume::mount(open(), cache).expect("not an ext2 volume");
    let mut r = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut m = Model { things: BTreeMap::from([(ROOT, Thing::Dir(BTreeMap::new()))]), open: Vec::new() };
    for entry in v.list(ROOT).unwrap() {
        if entry.name == b"lost+found" {
            v.rmdir(ROOT, b"lost+found").unwrap();
        }
    }
    let start = v.usage().unwrap();
    let mut full = 0;
    let mut done = [0usize; 12];
    for step in 0..steps {
        let dirs: Vec<u32> = m.things.iter().filter(|(_, t)| matches!(t, Thing::Dir(_))).map(|(&n, _)| n).collect();
        let files: Vec<u32> = m.things.iter().filter(|(_, t)| matches!(t, Thing::File(..))).map(|(&n, _)| n).collect();
        // A few directories get most of the names, so they grow past a block.
        let dir = dirs[if r.next(3) > 0 { r.next(dirs.len().min(3)) } else { r.next(dirs.len()) }];
        let dir2 = dirs[r.next(dirs.len())];
        let new_name = |r: &mut Random| -> Vec<u8> {
            let length = if r.next(20) == 0 { 200 + r.next(56) } else { 1 + r.next(24) };
            let mut name = format!("n{}", r.next(300)).into_bytes();
            while name.len() < length { name.push(b'a' + r.next(26) as u8); }
            name
        };
        let old_name = |r: &mut Random, m: &mut Model, dir: u32| -> Option<(Vec<u8>, u32)> {
            let names = m.dir(dir);
            if names.is_empty() { None } else { let i = r.next(names.len()); names.iter().nth(i).map(|(n, &i)| (n.clone(), i)) }
        };
        let op = r.next(100);
        let mut count = |i: usize| done[i] += 1;
        match op {
            0..=17 => { // a file, directory, device
                let name = new_name(&mut r);
                let (mode, device) = match r.next(8) { 0 | 1 => (S_IFDIR | 0o755, 0), 2 => (S_IFCHR | 0o600, [0x103, 0x88001, 0x12_3456][r.next(3)]), 3 => (S_IFIFO | 0o644, 0), _ => (S_IFREG | 0o4755, 0) };
                let exists = m.dir(dir).contains_key(&name);
                match v.create(dir, &name, mode, device, (step as u32 * 40_503, 70_000)) {
                    Ok(n) => {
                        assert!(!exists && !m.things.contains_key(&n), "step {step}");
                        let made = v.inode(n).unwrap();
                        assert_eq!((made.mode, made.uid, made.gid), (mode, step as u32 * 40_503, 70_000));
                        m.dir(dir).insert(name, n);
                        m.things.insert(n, match mode & S_IFMT { S_IFREG => Thing::File(BTreeMap::new(), 0), S_IFDIR => Thing::Dir(BTreeMap::new()), _ => Thing::Device(mode, device) });
                        count(0);
                    }
                    Err(Error::AlreadyExists) => assert!(exists),
                    Err(Error::DiskFull) => full += 1,
                    Err(e) => panic!("step {step}: create: {e:?}"),
                }
            }
            18..=22 => {
                let (name, target) = (new_name(&mut r), vec![b'x'; [1, 59, 60, 61, 700][r.next(5)]]);
                match v.symlink(dir, &name, &target, (0, 0)) {
                    Ok(n) => { assert!(m.dir(dir).insert(name, n).is_none()); m.things.insert(n, Thing::Link(target)); count(1) }
                    Err(Error::AlreadyExists) => assert!(m.dir(dir).contains_key(&name)),
                    Err(Error::DiskFull) => full += 1,
                    Err(e) => panic!("step {step}: symlink: {e:?}"),
                }
            }
            23..=28 if !files.is_empty() => { // another name
                let (n, name) = (files[r.next(files.len())], new_name(&mut r));
                match v.link(n, dir, &name) {
                    Ok(()) => { assert!(m.dir(dir).insert(name, n).is_none()); count(2) }
                    Err(Error::AlreadyExists) => assert!(m.dir(dir).contains_key(&name)),
                    Err(Error::NotFound) => assert!(m.open.contains(&n)),
                    Err(Error::DiskFull) => full += 1,
                    Err(e) => panic!("step {step}: link: {e:?}"),
                }
            }
            29..=43 => { // unlink or rmdir
                let Some((name, n)) = old_name(&mut r, &mut m, dir) else { continue };
                if m.is_dir(n) {
                    assert_eq!(v.unlink(dir, &name), Err(Error::IsADirectory));
                    let empty = m.dir(n).is_empty();
                    assert_eq!(v.rmdir(dir, &name), if empty { Ok(()) } else { Err(Error::NotEmpty) }, "step {step}");
                    if empty { m.dir(dir).remove(&name); m.things.remove(&n); count(3) }
                } else {
                    assert_eq!(v.rmdir(dir, &name), Err(Error::NotADirectory));
                    let gone = v.unlink(dir, &name).unwrap();
                    m.dir(dir).remove(&name);
                    assert_eq!(gone, (m.names(n) == 0).then_some(n), "step {step}");
                    if gone.is_some() {
                        if r.next(3) == 0 && matches!(m.things[&n], Thing::File(..)) { m.open.push(n); }
                        else { v.release(n).unwrap(); m.things.remove(&n); }
                    }
                    count(4);
                }
            }
            44..=57 => { // rename
                let Some((from, n)) = old_name(&mut r, &mut m, dir) else { continue };
                let to = if r.next(3) == 0 { old_name(&mut r, &mut m, dir2).map(|(n, _)| n) } else { None }.unwrap_or_else(|| new_name(&mut r));
                let there = m.dir(dir2).get(&to).copied();
                if let Some(t) = there && r.next(3) == 0 {
                    let bad = (m.is_dir(n) && m.inside(dir2, n)) || (m.is_dir(t) && m.inside(dir, t));
                    let result = v.exchange(dir, &from, dir2, &to);
                    if n == t { assert_eq!(result, Ok(())); }
                    else if bad { assert_eq!(result, Err(Error::InvalidArgument), "step {step}"); }
                    else { result.unwrap(); m.dir(dir).insert(from, t); m.dir(dir2).insert(to, n); count(5) }
                    continue;
                }
                let result = v.rename(dir, &from, dir2, &to, false);
                let expected = match there {
                    Some(t) if t == n => { assert_eq!(result, Ok(None)); continue }
                    _ if m.is_dir(n) && m.inside(dir2, n) => Err(Error::InvalidArgument),
                    Some(t) if m.is_dir(n) && !m.is_dir(t) => Err(Error::NotADirectory),
                    Some(t) if !m.is_dir(n) && m.is_dir(t) => Err(Error::IsADirectory),
                    Some(t) if m.is_dir(t) && !m.dir(t).is_empty() => Err(Error::NotEmpty),
                    Some(t) if !m.is_dir(t) && m.names(t) == 1 => Ok(Some(t)),
                    _ => Ok(None),
                };
                if result == Err(Error::DiskFull) { full += 1; continue }
                assert_eq!(result, expected, "step {step}: rename");
                if result.is_ok() {
                    m.dir(dir).remove(&from);
                    m.dir(dir2).insert(to, n);
                    if let Some(t) = there && m.names(t) == 0 {
                        if !m.is_dir(t) { v.release(t).unwrap(); }
                        m.things.remove(&t);
                    }
                    count(6);
                }
            }
            58..=84 if !files.is_empty() => { // write, sometimes far past the end
                let n = files[r.next(files.len())];
                let Thing::File(_, size) = m.things[&n] else { panic!() };
                let limit = v.max_file_size() - 100_000;
                let offset = match r.next(12) { 0 => r.next(300_000) as u64, 1 => r.next(80_000_000) as u64, 2 => (r.next(1 << 40) as u64).min(limit), 3..=5 => r.next(size as usize + 1) as u64, _ => size }.min(limit);
                let data: Vec<u8> = { let seed = r.next(250) as u8; let most = if r.next(6) == 0 { 90_000 } else { 6000 }; (0..1 + r.next(most)).map(|i| (i as u8).wrapping_mul(31) ^ seed | 1).collect() };
                if write(&mut v, &mut m, n, offset, &data) { count(7) } else {
                    full += 1; // nothing changed; make some room
                    if r.next(4) == 0 { truncate(&mut v, &mut m, n, 0); }
                }
            }
            85..=92 if !files.is_empty() => {
                let n = files[r.next(files.len())];
                let Thing::File(_, size) = m.things[&n] else { panic!() };
                let to = match r.next(4) { 0 => 0, 1 => size + r.next(1 << 30) as u64, _ => r.next(size as usize + 1) as u64 }.min(v.max_file_size());
                truncate(&mut v, &mut m, n, to);
                count(8);
            }
            93..=95 => { // close a file without a name
                if !m.open.is_empty() {
                    let n = m.open.swap_remove(r.next(m.open.len()));
                    v.release(n).unwrap();
                    m.things.remove(&n);
                    count(9);
                }
            }
            96..=97 => { // times and modes
                let n = *m.things.keys().nth(r.next(m.things.len())).unwrap();
                let t = Time { seconds: r.next(17_000_000_000) as i64 - 2_000_000_000, nanos: r.next(1_000_000_000) as u32 };
                let t = v.clamp_time(t);
                v.update(n, |i| { i.modified = t; i.accessed = t; i.uid = 70_000; i.gid = 100_001 }).unwrap();
                let i = v.inode(n).unwrap();
                assert_eq!((i.modified, i.accessed, i.uid, i.gid), (t, t, 70_000, 100_001), "step {step}");
                count(10);
            }
            _ => v.flush(false).unwrap(),
        }
        if step % 2000 == 1999 {
            for n in core::mem::take(&mut m.open) { v.release(n).unwrap(); m.things.remove(&n); }
            compare(&mut v, &m, step);
            v.flush(true).unwrap();
            assert!(!v.needs_flush());
            e2fsck(path, step);
            v = Volume::mount(open(), cache).unwrap();
            assert!(v.was_clean());
            compare(&mut v, &m, step);
        }
    }
    // Remove everything: every block and inode must come back.
    for n in core::mem::take(&mut m.open) { v.release(n).unwrap(); m.things.remove(&n); }
    fn clear(v: &mut Volume<Image>, m: &mut Model, dir: u32) {
        for (name, n) in m.dir(dir).clone() {
            if m.is_dir(n) { clear(v, m, n); v.rmdir(dir, &name).unwrap(); }
            else if let Some(n) = v.unlink(dir, &name).unwrap() { v.release(n).unwrap(); }
        }
    }
    clear(&mut v, &mut m, ROOT);
    let end = v.usage().unwrap();
    let grown = v.inode(ROOT).unwrap().sectors as u64 * 512 / end.block_size;
    v.flush(true).unwrap();
    e2fsck(path, steps);
    assert_eq!(end.free_inodes, start.free_inodes);
    assert!(start.free_blocks - end.free_blocks < grown + 1, "{} blocks lost", start.free_blocks - end.free_blocks);
    println!("seed {seed}: {steps} steps OK {done:?}, full {full} times, max file {}", v.max_file_size());
}
