// ext2crash: runs the kernel's ext2 driver (src/ext2.rs) on this machine,
// stops it at random places, as if a stick had been pulled out, has it
// repair the volume (src/ext2/repair.rs), and checks that e2fsck finds
// nothing more to do, and that every file that had been stored and wasn't
// touched since is still there and the same.
//
//   rustc -O --edition 2024 -o /tmp/ext2crash scripts/ext2crash.rs
//   mke2fs -q -t ext2 -b 1024 -I 256 -O none,filetype,sparse_super,large_file,resize_inode x.img 8M
//   /tmp/ext2crash x.img SEED ROUNDS     (x.img itself isn't changed)
//   /tmp/ext2crash x.img repair          (makes x.img.repaired)
//
// Needs e2fsck (e2fsprogs).

extern crate alloc;

#[path = "../src/error.rs"]
#[allow(dead_code)]
mod error;
#[path = "../src/ext2.rs"]
#[allow(dead_code)]
mod ext2;

use error::Error;
use ext2::*;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// What the stick has, and what was written to it since the last sync.
#[derive(Default)]
struct Stick {
    bytes: Vec<u8>,
    writes: Vec<(usize, Vec<u8>)>,
    stored: Vec<u8>,
    clock: i64,
}

#[derive(Clone)]
struct Image(Rc<RefCell<Stick>>);

impl Device for Image {
    fn read(&mut self, sector: u64, buffers: &mut [&mut [u8]]) -> Result<()> {
        let stick = self.0.borrow();
        let mut at = sector as usize * 512;
        for buffer in buffers {
            buffer.copy_from_slice(stick.bytes.get(at..at + buffer.len()).ok_or(Error::DeviceFailed)?);
            at += buffer.len();
        }
        Ok(())
    }
    fn write(&mut self, sector: u64, buffers: &[&[u8]]) -> Result<()> {
        let mut stick = self.0.borrow_mut();
        let mut at = sector as usize * 512;
        for buffer in buffers {
            stick.bytes.get_mut(at..at + buffer.len()).ok_or(Error::DeviceFailed)?.copy_from_slice(buffer);
            stick.writes.push((at, buffer.to_vec()));
            at += buffer.len();
        }
        Ok(())
    }
    fn store(&mut self) -> Result<()> {
        let stick = &mut *self.0.borrow_mut();
        // (Empty: nobody asks what's stored.)
        for (at, data) in stick.writes.drain(..) {
            if let Some(there) = stick.stored.get_mut(at..at + data.len()) { there.copy_from_slice(&data) }
        }
        Ok(())
    }
    fn now(&self) -> Time {
        self.0.borrow_mut().clock += 1;
        Time { seconds: 1_790_000_000 + self.0.borrow().clock, nanos: 5 }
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

/// What's at each path. A file's contents are told by its seed and size.
#[derive(Clone, PartialEq, Debug)]
enum Thing {
    File(u32, Vec<u8>),
    Link(u32, Vec<u8>),
    Dir(u32),
}
impl Thing {
    fn number(&self) -> u32 {
        match self { Thing::File(n, _) | Thing::Link(n, _) | Thing::Dir(n) => *n }
    }
}
type Tree = BTreeMap<String, Thing>;

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap()
}
fn number(tree: &Tree, dir: &str) -> u32 {
    if dir.is_empty() { ROOT } else { tree[dir].number() }
}

fn write(v: &mut Volume<Image>, number: u32, data: &[u8]) -> Result<()> {
    v.prepare_write(number, 0, data.len() as u64)?;
    let mut padded = data.to_vec();
    padded.resize(data.len().next_multiple_of(PAGE_SIZE), 0);
    let pages: Vec<(u64, &[u8])> = padded.chunks(PAGE_SIZE).enumerate().map(|(i, page)| (i as u64, page)).collect();
    v.write_pages(number, &pages)
}

fn read(v: &mut Volume<Image>, number: u32) -> Vec<u8> {
    let size = v.inode(number).unwrap().size as usize;
    let mut bytes = vec![0; size.next_multiple_of(PAGE_SIZE)];
    let mut pages: Vec<&mut [u8]> = bytes.chunks_mut(PAGE_SIZE).collect();
    v.read_pages(number, 0, &mut pages).unwrap();
    bytes.truncate(size);
    bytes
}

/// One random thing. Which paths it had to do with.
fn step(v: &mut Volume<Image>, tree: &mut Tree, r: &mut Random) -> Vec<String> {
    let mut dirs: Vec<String> = tree.iter().filter(|(_, t)| matches!(t, Thing::Dir(_))).map(|(p, _)| p.clone()).collect();
    dirs.push(String::new());
    let dir = dirs[r.next(dirs.len())].clone();
    let new = format!("{dir}/{}{}", ["f", "note", "a-rather-long-name-that-fills-directories-"][r.next(3)], r.next(400));
    let old = (!tree.is_empty()).then(|| tree.keys().nth(r.next(tree.len())).unwrap().clone());
    let parent = number(tree, &dir);
    let name = split(&new).1.as_bytes().to_vec();
    let contents = |r: &mut Random| -> Vec<u8> {
        let (seed, most) = (r.next(250) as u8, [500, 9000, 60_000, 400_000][[0, 0, 0, 1, 1, 1, 2, 3][r.next(8)]]);
        (0..1 + r.next(most)).map(|i| (i as u8).wrapping_mul(31) ^ (i >> 8) as u8 ^ seed | 1).collect()
    };
    match r.next(20) {
        0..=7 if !tree.contains_key(&new) => {
            let Ok(n) = v.create(parent, &name, S_IFREG | 0o644, 0, (0, 0)) else { return vec![] };
            let data = contents(r);
            let data = if write(v, n, &data).is_ok() { data } else { vec![] };
            // (Full: it may have become longer, as on Velora.)
            if data.is_empty() { v.truncate(n, 0).unwrap(); }
            tree.insert(new.clone(), Thing::File(n, data));
            vec![new]
        }
        8..=9 if !tree.contains_key(&new) => {
            let Ok(n) = v.create(parent, &name, S_IFDIR | 0o755, 0, (0, 0)) else { return vec![] };
            tree.insert(new.clone(), Thing::Dir(n));
            vec![new]
        }
        10 if !tree.contains_key(&new) => {
            let target = vec![b'x'; [1, 59, 60, 61, 700][r.next(5)]];
            let Ok(n) = v.symlink(parent, &name, &target, (0, 0)) else { return vec![] };
            tree.insert(new.clone(), Thing::Link(n, target));
            vec![new]
        }
        11..=13 => {
            // Write it again, longer or shorter.
            let Some(old) = old else { return vec![] };
            let Some(Thing::File(n, data)) = tree.get_mut(&old) else { return vec![] };
            v.truncate(*n, 0).unwrap();
            *data = contents(r);
            if write(v, *n, data).is_err() { v.truncate(*n, 0).unwrap(); data.clear(); }
            // (It may have another name, too.)
            let (n, data) = (*n, data.clone());
            for thing in tree.values_mut() {
                if let Thing::File(other, its) = thing && *other == n { its.clone_from(&data); }
            }
            vec![old]
        }
        14..=17 => {
            let Some(old) = old else { return vec![] };
            let (dir, name) = split(&old);
            let dir = number(tree, dir);
            if let Thing::Dir(_) = tree[&old] {
                if v.rmdir(dir, name.as_bytes()).is_err() { return vec![] }
            } else if let Some(n) = v.unlink(dir, name.as_bytes()).unwrap() {
                v.release(n).unwrap();
            }
            tree.remove(&old);
            vec![old]
        }
        18..=19 => {
            let Some(old) = old else { return vec![] };
            if tree.contains_key(&new) || new.starts_with(&format!("{old}/")) || new == old { return vec![] }
            let from = number(tree, split(&old).0);
            if v.rename(from, split(&old).1.as_bytes(), parent, &name, true).is_err() { return vec![] }
            // (All that's in it has another path now.)
            let below: Vec<String> = tree.keys().filter(|path| **path == old || path.starts_with(&format!("{old}/"))).cloned().collect();
            let mut touched = Vec::new();
            for path in below {
                let thing = tree.remove(&path).unwrap();
                let to = format!("{new}{}", &path[old.len()..]);
                touched.extend([path, to.clone()]);
                tree.insert(to, thing);
            }
            touched
        }
        _ => vec![],
    }
}

fn find(v: &mut Volume<Image>, path: &str) -> Option<u32> {
    path.split('/').skip(1).try_fold(ROOT, |dir, name| v.lookup(dir, name.as_bytes()).ok()?)
}

fn e2fsck(bytes: &[u8], file: &str) -> std::result::Result<(), String> {
    std::fs::write(file, bytes).unwrap();
    let out = std::process::Command::new("e2fsck").args(["-fn", file]).output().expect("e2fsck");
    if out.status.success() { Ok(()) } else { Err(format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))) }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args[2] == "repair" {
        // Only that, for one image: to IMAGE.repaired.
        let stick = Rc::new(RefCell::new(Stick { bytes: std::fs::read(&args[1]).unwrap(), ..Stick::default() }));
        let mut v = Volume::mount(Image(stick.clone()), 64 * 1024).expect("not an ext2 volume");
        println!("clean: {}, {:?}", v.was_clean(), v.repair());
        std::fs::write(format!("{}.repaired", args[1]), &stick.borrow().bytes).unwrap();
        return;
    }
    let (seed, rounds) = (args[2].parse::<u64>().unwrap(), args[3].parse::<usize>().unwrap());
    let file = format!("{}.{seed}", args[1]);
    let mut r = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut bytes = std::fs::read(&args[1]).unwrap();
    let mut tree = Tree::new();
    let (mut unclean, mut total, mut checked) = (0, Repaired::default(), 0);
    for round in 0..rounds {
        let cache = [64 * 1024, 2 * 1024 * 1024][r.next(2)];
        let stick = Rc::new(RefCell::new(Stick { bytes: bytes.clone(), writes: vec![], stored: vec![], clock: round as i64 * 1000 }));
        let mut v = Volume::mount(Image(stick.clone()), cache).expect("not an ext2 volume");
        assert!(v.was_clean());
        for _ in 0..r.next(40) { step(&mut v, &mut tree, &mut r); }
        v.flush(true).unwrap();
        // From here on it's not certain what arrives.
        let before = stick.borrow().bytes.clone();
        (stick.borrow_mut().writes, stick.borrow_mut().stored) = (vec![], before);
        let stored = tree.clone();
        let mut touched = BTreeSet::new();
        for _ in 0..1 + r.next(30) {
            touched.extend(step(&mut v, &mut tree, &mut r));
            if r.next(12) == 0 { v.flush(false).unwrap(); }
        }
        if r.next(3) > 0 { v.flush(false).unwrap(); }
        let writes = core::mem::take(&mut stick.borrow_mut().writes);
        drop(v);
        // Either the first of the writes, the last of them in part, or any of
        // them, since it was last told to store them.
        let mut now = core::mem::take(&mut stick.borrow_mut().stored);
        let in_order = r.next(2) == 0;
        let stop = r.next(writes.len() + 1);
        for (index, (at, data)) in writes.iter().enumerate() {
            let arrives = if in_order { index <= stop } else { r.next(100) < [50, 90, 98][stop % 3] };
            if arrives {
                let length = if in_order && index == stop { r.next(data.len() / 512 + 1) * 512 } else { data.len() };
                now[*at..at + length].copy_from_slice(&data[..length]);
            }
        }
        let stopped = now.clone();
        let stick = Rc::new(RefCell::new(Stick { bytes: now, writes: vec![], stored: vec![], clock: round as i64 * 1000 + 500 }));
        let mut v = Volume::mount(Image(stick.clone()), cache).expect("not mounted after a stop");
        let fail = |what: String| -> ! {
            std::fs::write(format!("{file}.stopped"), &stopped).unwrap();
            panic!("seed {seed} round {round}: {what}\n(before the repair: {file}.stopped)");
        };
        if !v.was_clean() {
            unclean += 1;
            match v.repair() {
                Ok(done) => { total.found += done.found; total.names += done.names; total.shared += done.shared }
                Err(why) => fail(format!("the repair failed: {why:?}")),
            }
        }
        // (A rename that was cut short leaves a file with two names.)
        let numbers: BTreeSet<u32> = touched.iter().filter_map(|path| stored.get(path)).map(|thing| thing.number()).collect();
        for (path, thing) in &stored {
            if touched.contains(path) || numbers.contains(&thing.number()) { continue }
            checked += 1;
            let there = find(&mut v, path);
            if there != Some(thing.number()) { fail(format!("{path} is gone ({there:?})")) }
            let same = match thing {
                Thing::File(n, data) => read(&mut v, *n) == *data,
                Thing::Link(n, target) => v.read_link(*n).as_ref() == Ok(target),
                Thing::Dir(_) => true,
            };
            if !same {
                let (n, now) = (thing.number(), if let Thing::File(n, _) = thing { read(&mut v, *n) } else { vec![] });
                let was = if let Thing::File(_, data) = thing { data.clone() } else { vec![] };
                let at = now.iter().zip(&was).position(|(a, b)| a != b);
                fail(format!("{path} (inode {n}) has changed: {} bytes, were {}, first at {at:?}; {:?}", now.len(), was.len(), v.inode(n)))
            }
        }
        drop(v);
        let after = stick.borrow().bytes.clone();
        if let Err(what) = e2fsck(&after, &file) { fail(what) }
        // It goes on with what's there now.
        let mut v = Volume::mount(Image(Rc::new(RefCell::new(Stick { bytes: after.clone(), ..Stick::default() }))), cache).unwrap();
        assert!(v.was_clean());
        tree.clear();
        let mut left = vec![(String::new(), ROOT)];
        while let Some((dir, n)) = left.pop() {
            for entry in v.list(n).unwrap() {
                if entry.name == b"." || entry.name == b".." { continue }
                let path = format!("{dir}/{}", String::from_utf8(entry.name).unwrap());
                let thing = match entry.kind {
                    S_IFDIR => { left.push((path.clone(), entry.inode)); Thing::Dir(entry.inode) }
                    S_IFLNK => Thing::Link(entry.inode, v.read_link(entry.inode).unwrap()),
                    _ => Thing::File(entry.inode, read(&mut v, entry.inode)),
                };
                tree.insert(path, thing);
            }
        }
        bytes = after;
    }
    let _ = std::fs::remove_file(&file);
    println!("seed {seed}: {rounds} rounds OK, {unclean} repaired, {total:?}, {checked} files checked, {} at the end", tree.len());
}
