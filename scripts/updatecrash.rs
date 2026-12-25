// updatecrash: runs src/update.rs, which brings Velora's own files on a
// stick up to date, on this machine: from one made-up system to the next,
// with somebody's changes in between, stopped at random places as if the
// stick had been pulled out. In the end every file has to be the one it
// should be, and e2fsck has to find nothing.
//
//   rustc -O --edition 2024 -o /tmp/updatecrash scripts/updatecrash.rs
//   mke2fs -q -t ext2 -b 4096 -I 256 -O none,filetype,sparse_super,large_file x.img 16M
//   /tmp/updatecrash x.img SEED ROUNDS     (x.img itself isn't changed)
//
// Needs e2fsck (e2fsprogs).

extern crate alloc;

#[path = "../src/error.rs"]
#[allow(dead_code)]
mod error;
#[path = "../src/ext2.rs"]
#[allow(dead_code, unused_imports)]
mod ext2;
#[path = "../src/update.rs"]
mod update;

use error::Error;
use ext2::*;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// `writes`: those since it was last told to store them.
#[derive(Default)]
struct Stick {
    bytes: Vec<u8>,
    stored: Vec<u8>,
    writes: Vec<(usize, Vec<u8>)>,
    /// It's pulled out after so many.
    left: usize,
    clock: i64,
}

#[derive(Clone)]
struct Image(Rc<RefCell<Stick>>);

impl Image {
    fn new(bytes: &[u8], clock: i64, left: usize) -> Image {
        Image(Rc::new(RefCell::new(Stick { bytes: bytes.to_vec(), stored: bytes.to_vec(), writes: vec![], left, clock })))
    }
}

impl Device for Image {
    fn read(&mut self, sector: u64, buffers: &mut [&mut [u8]]) -> Result<()> {
        let stick = self.0.borrow();
        if stick.left == 0 { return Err(Error::DeviceFailed) }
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
            if stick.left == 0 { return Err(Error::DeviceFailed) }
            stick.left -= 1;
            stick.bytes.get_mut(at..at + buffer.len()).ok_or(Error::DeviceFailed)?.copy_from_slice(buffer);
            stick.writes.push((at, buffer.to_vec()));
            at += buffer.len();
        }
        Ok(())
    }
    fn store(&mut self) -> Result<()> {
        let stick = &mut *self.0.borrow_mut();
        if stick.left == 0 { return Err(Error::DeviceFailed) }
        for (at, data) in stick.writes.drain(..) { stick.stored[at..at + data.len()].copy_from_slice(&data); }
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

#[derive(Clone, PartialEq, Debug)]
enum Thing { File(Vec<u8>), Link(Vec<u8>), Dir }
type Tree = BTreeMap<String, Thing>;

fn split(path: &str) -> (&str, &[u8]) {
    let (dir, name) = path.rsplit_once('/').unwrap();
    (dir, name.as_bytes())
}
fn find(v: &mut Volume<Image>, path: &str) -> u32 {
    path.split('/').skip(1).fold(ROOT, |dir, name| v.lookup(dir, name.as_bytes()).unwrap().unwrap())
}
fn put(v: &mut Volume<Image>, path: &str, thing: &Thing) {
    let (dir, name) = split(path);
    let dir = find(v, dir);
    match thing {
        Thing::Dir => { v.create(dir, name, S_IFDIR | 0o755, 0, (0, 0)).unwrap(); }
        Thing::Link(target) => { v.symlink(dir, name, target, (0, 0)).unwrap(); }
        Thing::File(data) => {
            let n = v.create(dir, name, S_IFREG | 0o644, 0, (0, 0)).unwrap();
            if data.is_empty() { return }
            v.prepare_write(n, 0, data.len() as u64).unwrap();
            let mut padded = data.clone();
            padded.resize(data.len().next_multiple_of(PAGE_SIZE), 0xEE);
            let pages: Vec<(u64, &[u8])> = padded.chunks(PAGE_SIZE).enumerate().map(|(i, page)| (i as u64, page)).collect();
            v.write_pages(n, &pages).unwrap();
        }
    }
}
fn remove(v: &mut Volume<Image>, path: &str, thing: &Thing) {
    let (dir, name) = split(path);
    let dir = find(v, dir);
    if *thing == Thing::Dir { return v.rmdir(dir, name).unwrap() }
    if let Some(n) = v.unlink(dir, name).unwrap() { v.release(n).unwrap() }
}
fn all(v: &mut Volume<Image>) -> Tree {
    let (mut tree, mut left) = (Tree::new(), vec![(String::new(), ROOT)]);
    while let Some((dir, n)) = left.pop() {
        for entry in v.list(n).unwrap() {
            if entry.name == b"." || entry.name == b".." { continue }
            let path = format!("{dir}/{}", String::from_utf8(entry.name).unwrap());
            if path.starts_with("/lost+found") || path == "/etc/velora-system" { continue }
            let inode = v.inode(entry.inode).unwrap();
            let thing = if inode.is_dir() {
                left.push((path.clone(), entry.inode));
                Thing::Dir
            } else if inode.is_link() {
                Thing::Link(v.read_link(entry.inode).unwrap())
            } else {
                let mut bytes = vec![0; (inode.size as usize).next_multiple_of(PAGE_SIZE)];
                let mut pages: Vec<&mut [u8]> = bytes.chunks_mut(PAGE_SIZE).collect();
                v.read_pages(entry.inode, 0, &mut pages).unwrap();
                bytes.truncate(inode.size as usize);
                Thing::File(bytes)
            };
            tree.insert(path, thing);
        }
    }
    tree
}

fn thing(r: &mut Random) -> Thing {
    let most = [1, 300, 5000, 90_000, 700_000][[0, 1, 1, 2, 2, 2, 3, 3, 3, 4][r.next(10)]];
    let (seed, size) = (r.next(256) as u8, r.next(most));
    match r.next(8) {
        0 => Thing::Link(vec![b'a' + r.next(26) as u8; [3, 59, 60, 300][r.next(4)]]),
        _ => Thing::File((0..size).map(|i| (i as u8).wrapping_mul(29) ^ (i >> 8) as u8 ^ seed).collect()),
    }
}
/// The next system: mostly what the last was.
fn system(last: &Tree, r: &mut Random) -> Tree {
    let mut tree = last.clone();
    for path in last.keys().filter(|path| path.matches('/').count() > 1) {
        match r.next(12) {
            0 if last[path] == Thing::Dir => tree.retain(|other, _| other != path && !other.starts_with(&format!("{path}/"))),
            0 => { tree.remove(path); }
            1..=3 if last[path] != Thing::Dir && tree.contains_key(path) => {
                // Now and then what was a file is a directory.
                tree.insert(path.clone(), if r.next(6) == 0 { Thing::Dir } else { thing(r) });
            }
            _ => {}
        }
    }
    for dir in ["/etc", "/bin", "/root", "/home", "/usr"] { tree.insert(dir.into(), Thing::Dir); }
    for _ in 0..r.next(25) {
        let dirs: Vec<String> = tree.iter().filter(|(_, t)| **t == Thing::Dir).map(|(p, _)| p.clone()).collect();
        let path = format!("{}/s{}", dirs[r.next(dirs.len())], r.next(60));
        if path.len() < 60 && !tree.contains_key(&path) { tree.insert(path, if r.next(5) == 0 { Thing::Dir } else { thing(r) }); }
    }
    tree
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (seed, rounds) = (args[2].parse::<u64>().unwrap(), args[3].parse::<usize>().unwrap());
    let empty = std::fs::read(&args[1]).unwrap();
    let file = format!("{}.u{seed}", args[1]);
    let mut r = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let make = |tree: &Tree, clock: i64| -> Vec<u8> {
        let image = Image::new(&empty, clock, usize::MAX);
        let mut v = Volume::mount(image.clone(), 1 << 20).unwrap();
        for (path, thing) in tree { put(&mut v, path, thing) }
        v.flush(true).unwrap();
        image.0.borrow().bytes.clone()
    };
    let (mut pulls, mut kept_count, mut written, mut removed, mut same) = (0, 0, 0, 0, 0);
    let mut tree = system(&Tree::new(), &mut r);
    let mut new = make(&tree, 0);
    let mut stick = new.clone();
    let mut system_was = Tree::new(); // what the record says
    let mut user = tree.clone();
    // What somebody has written since, even if the same is in it.
    let mut touched: BTreeSet<String> = BTreeSet::new();
    for round in 0..rounds {
        let clock = 10_000 + round as i64 * 10_000;
        // What should be there afterwards. `system_was` is what Velora put
        // there, `user` what's there now.
        let mine = |path: &String| !touched.contains(path) && system_was.get(path) == user.get(path) || user.get(path) == tree.get(path);
        let mut wanted = user.clone();
        for (path, thing) in &tree {
            let parent = split(path).0;
            let there = user.get(path);
            let peoples = path.starts_with("/root/") || path.starts_with("/home/");
            let has_parent = parent.is_empty() || wanted.get(parent) == Some(&Thing::Dir);
            match there {
                None if !has_parent || peoples && system_was.contains_key(path) => {}
                Some(there) if !mine(path) || *there == Thing::Dir => {}
                _ => { wanted.insert(path.clone(), thing.clone()); }
            }
        }
        for (path, was) in system_was.iter().rev().filter(|(path, _)| !tree.contains_key(*path)) {
            let inside = format!("{path}/");
            if user.get(path) == Some(was) && !touched.contains(path) && !wanted.keys().any(|other| other.starts_with(&inside)) { wanted.remove(path); }
        }

        let name = format!("system {round}");
        for attempt in 0.. {
            let most = [20, 200, 3000][r.next(3)];
            let left = if attempt < r.next(5) { r.next(most) + 1 } else { usize::MAX };
            let image = Image::new(&stick, clock + 1000 * attempt as i64, left);
            let result = (|| {
                let mut v = Volume::mount(image.clone(), 1 << 20).ok_or(Error::DeviceFailed)?;
                if !v.was_clean() { v.repair()?; }
                let done = update::update(&mut Volume::mount(Image::new(&new, clock, usize::MAX), 1 << 20).unwrap(), &name, &mut v)?;
                v.flush(true)?;
                v.device().store()?;
                Ok::<_, Error>(done)
            })();
            let state = image.0.borrow();
            if state.left > 0 {
                let done = result.unwrap_or_else(|why| panic!("seed {seed} round {round}: {why:?}"));
                if let Some(done) = done { kept_count += done.kept; written += done.written; removed += done.removed; } else { same += 1 }
                stick = state.bytes.clone();
                break;
            }
            // Pulled out: of what it wasn't told to store, only some is.
            pulls += 1;
            stick = state.stored.clone();
            let share = [0, 50, 95, 100][r.next(4)];
            for (at, data) in &state.writes {
                if r.next(100) < share { stick[*at..at + data.len()].copy_from_slice(data); }
            }
        }
        std::fs::write(&file, &stick).unwrap();
        let out = std::process::Command::new("e2fsck").args(["-fn", &file]).output().expect("e2fsck");
        assert!(out.status.success(), "seed {seed} round {round}: {}", String::from_utf8_lossy(&out.stdout));
        let image = Image::new(&stick, clock + 8000, usize::MAX);
        let mut v = Volume::mount(image.clone(), 1 << 20).unwrap();
        assert!(v.was_clean());
        let there = all(&mut v);
        let paths: BTreeSet<&String> = there.keys().chain(wanted.keys()).collect();
        for path in paths {
            let short = |thing: Option<&Thing>| thing.map(|t| { let mut s = format!("{t:?}"); s.truncate(60); s });
            assert!(there.get(path) == wanted.get(path), "seed {seed} round {round}: {path}\n  is     {:?}\n  wanted {:?}\n  was    {:?}\n  before {:?}\n  new    {:?}",
                short(there.get(path)), short(wanted.get(path)), short(user.get(path)), short(system_was.get(path)), short(tree.get(path)));
        }

        // Somebody uses it, and there's a new Velora.
        system_was = tree.clone();
        user = there;
        touched.retain(|path| user.contains_key(path) && user.get(path) != system_was.get(path));
        for _ in 0..r.next(12) {
            let paths: Vec<String> = user.keys().cloned().collect();
            let path = paths[r.next(paths.len())].clone();
            if user[&path] == Thing::Dir {
                let own = format!("{path}/{}{}", ["s", "mine"][r.next(2)], r.next(60));
                if !user.contains_key(&own) && own.len() < 60 {
                    let thing = if r.next(5) == 0 { Thing::Dir } else { thing(&mut r) };
                    put(&mut v, &own, &thing);
                    touched.insert(own.clone());
                    user.insert(own, thing);
                }
                continue;
            }
            remove(&mut v, &path, &user[&path]);
            user.remove(&path);
            if r.next(2) == 0 {
                let thing = thing(&mut r);
                put(&mut v, &path, &thing);
                touched.insert(path.clone());
                user.insert(path, thing);
            }
        }
        v.flush(true).unwrap();
        stick = image.0.borrow().bytes.clone();
        // (So that it doesn't fill up.)
        tree = system(&tree, &mut r);
        while tree.len() > 90 { let last = tree.keys().filter(|p| tree[*p] != Thing::Dir).nth(r.next(40)).unwrap().clone(); tree.remove(&last); }
        new = make(&tree, clock + 9000);
    }
    let _ = std::fs::remove_file(&file);
    println!("seed {seed}: {rounds} updates OK, pulled out {pulls} times; {written} files written, {removed} removed, {kept_count} kept, {same} had been finished");
}
