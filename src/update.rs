// ============================================================
// update.rs
// A stick has Velora twice: the files it starts with, which go to memory,
// and a volume that keeps what's saved (src/fs.rs). When the first are
// newer, this brings Velora's own files on the second up to date.
//
// Which are Velora's own is written down there, in RECORD, with the size
// and time of each. One that isn't as it was written down has been changed
// since, or is somebody's own, and stays as it is. See stick.md.
//
// It may be stopped at any point, by the stick being pulled out: the new
// files are all stored before the first takes an old one's place, and the
// record comes last, so the next start does the rest.
//
// scripts/updatecrash.rs tests it on Linux.
// ============================================================

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::Error;
use crate::ext2::{Device, Inode, PAGE_SIZE, ROOT, Result, S_IFDIR, S_IFMT, S_IFREG, Time, Volume};

/// What was put there. The first line says which system it was.
const RECORD: &str = "/etc/velora-system";
/// Where new files are until all of them are there.
const PLACE: &[u8] = b".velora-update";
/// These differ from one volume to the other, or have nothing to keep.
const NOT_THESE: [&str; 6] = ["/lost+found", "/proc", "/tmp", "/etc/velora-volume", "/etc/no-usb", RECORD];
/// What's been removed from here doesn't come back.
const PEOPLES: [&str; 2] = ["/root/", "/home/"];
/// So much is copied at a time.
const PIECE: usize = 64 * PAGE_SIZE;

/// What was done.
#[derive(Debug, Default, PartialEq)]
pub struct Updated {
    /// Files that are new, or newer.
    pub written: usize,
    /// Those that the new system doesn't have any more.
    pub removed: usize,
    /// Those that have been changed, so that they stay.
    pub kept: usize,
}

/// What tells whether a file is still the same one.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Mark {
    mode: u16,
    owner: (u32, u32),
    /// A device's number, or how many bytes. (Not a directory's.)
    size: u64,
    modified: Time,
}

impl Mark {
    fn of(inode: &Inode) -> Mark {
        // A directory changes with every file in it.
        let (size, modified) = if inode.is_dir() { (0, Time::default()) } else { (inode.size + inode.device(), inode.modified) };
        Mark { mode: inode.mode, owner: (inode.uid, inode.gid), size, modified }
    }

    fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

type Marks = BTreeMap<String, Mark>;

/// Bring `kept` up to date with `new`, which is called `name`. None if it
/// is already. If it fails, what's there still works, and the next start tries again.
pub fn update<A: Device, B: Device>(new: &mut Volume<A>, name: &str, kept: &mut Volume<B>) -> Result<Option<Updated>> {
    let (before, last) = read_record(kept)?;
    // From the last time, which may have been cut short.
    if clear(kept)? {
        store(kept)?;
    }
    if last == name {
        return Ok(None);
    }
    let result = bring(new, name, kept, before);
    if result.is_err() {
        // It may be full: then these have to go, at least.
        let _ = clear(kept).and_then(|_| kept.flush(false));
    }
    result.map(Some)
}

/// Have the drive store all that's been written, so that nothing written
/// later is there without it.
fn store<D: Device>(kept: &mut Volume<D>) -> Result<()> {
    kept.flush(false)?;
    kept.device().store()
}

fn bring<A: Device, B: Device>(new: &mut Volume<A>, name: &str, kept: &mut Volume<B>, before: Marks) -> Result<Updated> {
    let mut done = Updated::default();
    // Whatever goes is moved there too, and nothing is freed before what
    // took its place is stored: what's freed is used again at once.
    let place = kept.create(ROOT, PLACE, S_IFDIR | 0o700, 0, (0, 0))?;
    let mut files = BTreeMap::new();
    look(new, ROOT, "", &mut files)?;
    let marks: Marks = files.iter().map(|(path, (_, mark))| (path.clone(), *mark)).collect();

    // Directories first (each comes before what's in it), and what has to
    // be copied.
    let mut copies = Vec::new();
    for (path, (number, mark)) in &files {
        let there = match find(kept, path)? {
            Some(there) => Some(Mark::of(&kept.inode(there)?)),
            None => None,
        };
        match there {
            Some(there) if there == *mark => {}
            Some(there) if there.is_dir() && mark.is_dir() => {} // who may use it is up to them
            Some(there) if before.get(path) == Some(&there) && !there.is_dir() => {
                if mark.is_dir() {
                    let (dir, last) = split(path);
                    let parent = find(kept, dir)?.ok_or(Error::NotFound)?;
                    kept.rename(parent, last, place, format!("old{number}").as_bytes(), true)?;
                    kept.create(parent, last, mark.mode, 0, mark.owner)?;
                } else {
                    copies.push((path, *number));
                }
            }
            Some(there) => {
                // The same in it, but not from here: then it's as good.
                let own = find(kept, path)?.ok_or(Error::NotFound)?;
                if there.mode == mark.mode && there.owner == mark.owner && same(new, *number, kept, own)? {
                    kept.update(own, |inode| inode.modified = mark.modified)?;
                } else {
                    done.kept += 1;
                }
            }
            None if before.contains_key(path) && PEOPLES.iter().any(|dir| path.starts_with(dir)) => {}
            None => {
                // (What it would be in may be a file by now, or gone.)
                let (dir, last) = split(path);
                match find(kept, dir)? {
                    Some(parent) if kept.inode(parent)?.is_dir() => {
                        if mark.is_dir() {
                            kept.create(parent, last, mark.mode, 0, mark.owner)?;
                        } else {
                            copies.push((path, *number));
                        }
                    }
                    _ => done.kept += 1,
                }
            }
        }
    }

    let mut ready = Vec::new();
    for (index, (path, number)) in copies.iter().enumerate() {
        // The same, but from another day: that's quickly set right.
        if let Some(there) = find(kept, path)?
            && same(new, *number, kept, there)?
        {
            let mark = files[*path].1;
            kept.update(there, |inode| (inode.mode, inode.uid, inode.gid, inode.modified) = (mark.mode, mark.owner.0, mark.owner.1, mark.modified))?;
            continue;
        }
        let name = format!("{index}");
        copy(new, *number, kept, place, name.as_bytes())?;
        ready.push((name, *path));
    }
    store(kept)?;

    for (name, path) in &ready {
        let (dir, last) = split(path);
        let dir = find(kept, dir)?.ok_or(Error::NotFound)?;
        put(kept, place, name.as_bytes(), dir, last)?;
        done.written += 1;
    }
    store(kept)?;
    // What's in a directory goes before it.
    for (path, mark) in before.iter().rev().filter(|(path, _)| !marks.contains_key(*path)) {
        let Some(there) = find(kept, path)? else { continue };
        if Mark::of(&kept.inode(there)?) != *mark {
            continue;
        }
        let (dir, last) = split(path);
        let dir = find(kept, dir)?.ok_or(Error::NotFound)?;
        if mark.is_dir() {
            match kept.rmdir(dir, last) {
                Err(Error::NotEmpty) => continue,
                result => result?,
            }
        } else if let Some(old) = kept.unlink(dir, last)? {
            kept.release(old)?;
        }
        done.removed += 1;
    }
    store(kept)?;
    write_record(kept, place, name, &marks)?;
    store(kept)?;
    clear(kept)?;
    store(kept)?;
    Ok(done)
}

/// `/a/b/c`: `/a/b`, and `c`.
fn split(path: &str) -> (&str, &[u8]) {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    (dir, name.as_bytes())
}

/// The inode `path` leads to, if every part of it is really there: symbolic
/// links aren't followed.
fn find<D: Device>(volume: &mut Volume<D>, path: &str) -> Result<Option<u32>> {
    let mut at = ROOT;
    for name in path.split('/').filter(|name| !name.is_empty()) {
        if !volume.inode(at)?.is_dir() {
            return Ok(None);
        }
        match volume.lookup(at, name.as_bytes())? {
            Some(next) => at = next,
            None => return Ok(None),
        }
    }
    Ok(Some(at))
}

/// Note everything in directory `dir`, whose path is `path`.
fn look<D: Device>(volume: &mut Volume<D>, dir: u32, path: &str, files: &mut BTreeMap<String, (u32, Mark)>) -> Result<()> {
    for entry in volume.list(dir)? {
        if entry.name == b"." || entry.name == b".." {
            continue;
        }
        // (Velora's own have no such names.)
        let Ok(name) = core::str::from_utf8(&entry.name) else { continue };
        let path = format!("{path}/{name}");
        if name.contains('\n') || NOT_THESE.contains(&path.as_str()) {
            continue;
        }
        let mark = Mark::of(&volume.inode(entry.inode)?);
        if mark.is_dir() {
            look(volume, entry.inode, &path, files)?;
        }
        files.insert(path, (entry.inode, mark));
    }
    Ok(())
}

/// Remove PLACE and all that's in it. Whether there was one.
fn clear<D: Device>(kept: &mut Volume<D>) -> Result<bool> {
    let Some(place) = kept.lookup(ROOT, PLACE)? else { return Ok(false) };
    if !kept.inode(place)?.is_dir() {
        return Err(Error::NotADirectory);
    }
    for entry in kept.list(place)? {
        if entry.name == b"." || entry.name == b".." {
            continue;
        }
        if kept.inode(entry.inode)?.is_dir() {
            // Not one of these: a repair may have found it no better place.
            let lost = match kept.lookup(ROOT, b"lost+found")? {
                Some(lost) => lost,
                None => kept.create(ROOT, b"lost+found", S_IFDIR | 0o700, 0, (0, 0))?,
            };
            kept.rename(place, &entry.name, lost, format!("#{}", entry.inode).as_bytes(), true)?;
        } else if let Some(old) = kept.unlink(place, &entry.name)?
        {
            kept.release(old)?;
        }
    }
    kept.rmdir(ROOT, PLACE)?;
    Ok(true)
}

/// Give the file `new` in `place` the name `last` in `dir`. If there's one
/// of that name, it gets the other's, and only goes with PLACE: that way
/// there's always one of them.
fn put<D: Device>(kept: &mut Volume<D>, place: u32, new: &[u8], dir: u32, last: &[u8]) -> Result<()> {
    if kept.lookup(dir, last)?.is_some() {
        kept.exchange(place, new, dir, last)
    } else {
        kept.rename(place, new, dir, last, true).map(|_| ())
    }
}

/// Part of a file, from page `first` on.
fn piece<D: Device>(volume: &mut Volume<D>, number: u32, first: usize, bytes: &mut [u8]) -> Result<()> {
    let mut pages: Vec<&mut [u8]> = bytes.chunks_mut(PAGE_SIZE).collect();
    volume.read_pages(number, first as u64, &mut pages)
}

/// Whether two files have the same in them.
fn same<A: Device, B: Device>(a: &mut Volume<A>, one: u32, b: &mut Volume<B>, other: u32) -> Result<bool> {
    let (inode, there) = (a.inode(one)?, b.inode(other)?);
    if inode.kind() != there.kind() || inode.size != there.size {
        return Ok(false);
    }
    if inode.is_link() {
        return Ok(a.read_link(one)? == b.read_link(other)?);
    }
    if !inode.is_file() {
        return Ok(inode.device() == there.device());
    }
    let size = inode.size as usize;
    let (mut left, mut right) = (vec![0; PIECE], vec![0; PIECE]);
    for at in (0..size).step_by(PIECE) {
        let count = PIECE.min(size - at);
        let whole = count.next_multiple_of(PAGE_SIZE);
        piece(a, one, at / PAGE_SIZE, &mut left[..whole])?;
        piece(b, other, at / PAGE_SIZE, &mut right[..whole])?;
        if left[..count] != right[..count] {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copy file `number` of `new` to `name` in directory `dir`.
fn copy<A: Device, B: Device>(new: &mut Volume<A>, number: u32, kept: &mut Volume<B>, dir: u32, name: &[u8]) -> Result<()> {
    let inode = new.inode(number)?;
    let owner = (inode.uid, inode.gid);
    let copy = if inode.is_link() {
        let target = new.read_link(number)?;
        kept.symlink(dir, name, &target, owner)?
    } else {
        kept.create(dir, name, inode.mode, inode.device(), owner)?
    };
    if inode.is_file() && inode.size > 0 {
        let size = inode.size as usize;
        let mut bytes = vec![0; PIECE.min(size.next_multiple_of(PAGE_SIZE))];
        for at in (0..size).step_by(PIECE) {
            let count = PIECE.min(size - at);
            let bytes = &mut bytes[..count.next_multiple_of(PAGE_SIZE)];
            piece(new, number, at / PAGE_SIZE, bytes)?;
            // Nothing that was there before may show after its end.
            bytes[count..].fill(0);
            write(kept, copy, at, count, bytes)?;
        }
    }
    kept.update(copy, |there| (there.mode, there.modified) = (inode.mode, inode.modified))
}

/// Write `count` bytes, which `bytes` has with zeros up to a whole page.
fn write<D: Device>(volume: &mut Volume<D>, number: u32, at: usize, count: usize, bytes: &[u8]) -> Result<()> {
    volume.prepare_write(number, at as u64, (at + count) as u64)?;
    let pages: Vec<(u64, &[u8])> = bytes.chunks(PAGE_SIZE).enumerate().map(|(index, page)| ((at / PAGE_SIZE + index) as u64, page)).collect();
    volume.write_pages(number, &pages)
}

// ---- The record ----

/// What was put on the volume, and by which system. Nothing if there's no
/// record: then only what's the same is known to be Velora's own.
fn read_record<D: Device>(kept: &mut Volume<D>) -> Result<(Marks, String)> {
    const MOST: u64 = 16 << 20;
    let nothing = (Marks::new(), String::new());
    let Some(number) = find(kept, RECORD)? else { return Ok(nothing) };
    let inode = kept.inode(number)?;
    if !inode.is_file() || inode.size > MOST {
        return Ok(nothing);
    }
    let mut bytes = vec![0; (inode.size as usize).next_multiple_of(PAGE_SIZE)];
    piece(kept, number, 0, &mut bytes)?;
    bytes.truncate(inode.size as usize);
    let Ok(text) = String::from_utf8(bytes) else { return Ok(nothing) };
    let mut lines = text.lines();
    let name = String::from(lines.next().unwrap_or(""));
    Ok((lines.filter_map(parse).collect(), name))
}

fn line(path: &str, mark: &Mark) -> String {
    let Mark { mode, owner, size, modified } = mark;
    format!("{mode:o} {} {} {size} {} {} {path}\n", owner.0, owner.1, modified.seconds, modified.nanos)
}

fn parse(line: &str) -> Option<(String, Mark)> {
    let mut parts = line.splitn(7, ' ');
    let mark = Mark {
        mode: u16::from_str_radix(parts.next()?, 8).ok()?,
        owner: (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?),
        size: parts.next()?.parse().ok()?,
        modified: Time { seconds: parts.next()?.parse().ok()?, nanos: parts.next()?.parse().ok()? },
    };
    Some((String::from(parts.next()?), mark))
}

fn write_record<D: Device>(kept: &mut Volume<D>, place: u32, name: &str, marks: &Marks) -> Result<()> {
    let mut text = format!("{name}\n");
    marks.iter().for_each(|(path, mark)| text += &line(path, mark));
    let size = text.len();
    let mut bytes = text.into_bytes();
    bytes.resize(size.next_multiple_of(PAGE_SIZE), 0);
    let (dir, last) = split(RECORD);
    let Some(dir) = find(kept, dir)? else { return Ok(()) }; // without an /etc, no record
    const NEW: &[u8] = b"record";
    let number = kept.create(place, NEW, S_IFREG | 0o644, 0, (0, 0))?;
    write(kept, number, 0, size, &bytes)?;
    store(kept)?;
    put(kept, place, NEW, dir, last)
}
