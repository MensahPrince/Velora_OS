// ============================================================
// usb/files.rs
// /usb: the files on what's plugged in. Each volume that src/fat.rs can
// read is a directory there, by the name it has in /dev/usb, for as long as
// it's plugged in. Nothing has to be mounted.
//
// Volumes are looked at when somebody looks, and remembered by the disk's
// number, which no other disk ever gets. What's changed is on the stick
// within two seconds, or at once by `sync`.
// ============================================================

use super::storage::{self, Place};
use crate::error::Error;
use crate::fat::{self, Item, Source, Usage, Volume};
use crate::fs::DirEntry;
use crate::scheduler;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::{Mutex, MutexGuard};
use x86_64::instructions::interrupts::without_interrupts;

pub const PATH: &str = "/usb";

/// How often what's changed is written.
const INTERVAL: u64 = 1_000_000_000;

impl Source for Place {
    fn read(&self, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
        if Place::read(self, at, buffer)? == buffer.len() { Ok(()) } else { Err(Error::DeviceFailed) }
    }
    fn write(&self, at: u64, data: &[u8]) -> Result<(), Error> {
        Place::write(self, at, data)
    }
    fn flush(&self) -> Result<(), Error> {
        Place::flush(self)
    }
}

/// A volume, which one has at a time.
struct Shared(Mutex<Volume<Place>>);

impl Shared {
    /// (Whoever has it may be waiting for the stick, so others let it run.)
    fn lock(&self) -> MutexGuard<'_, Volume<Place>> {
        loop {
            if let Some(volume) = self.0.try_lock() {
                return volume;
            }
            scheduler::yield_now();
        }
    }
}

/// The places looked at so far, and the volume if there is one.
static VOLUMES: Mutex<Vec<(Place, Option<Arc<Shared>>)>> = Mutex::new(Vec::new());

fn volume(place: Place) -> Result<Option<Arc<Shared>>, Error> {
    let known = || VOLUMES.lock().iter().find(|(known, _)| *known == place).map(|(_, volume)| volume.clone());
    if let Some(volume) = without_interrupts(known) {
        return Ok(volume);
    }
    let volume = fat::open(place, place.bytes())?.map(|volume| Arc::new(Shared(Mutex::new(volume))));
    // Forget those that have been pulled out.
    let there: Vec<Place> = storage::disks().iter().flat_map(|disk| disk.places()).map(|(_, place)| place).collect();
    let (volume, gone) = without_interrupts(|| {
        let mut volumes = VOLUMES.lock();
        // Somebody else may have been faster. There can be only one.
        let volume = match volumes.iter().find(|(known, _)| *known == place) {
            Some((_, volume)) => volume.clone(),
            None => {
                volumes.push((place, volume.clone()));
                volume
            }
        };
        let gone: Vec<_> = volumes.extract_if(.., |(place, _)| !there.contains(place)).collect();
        (volume, gone)
    });
    drop(gone);
    Ok(volume)
}

/// Write everything that's been changed, on all sticks. The first error.
pub fn flush_all() -> Result<(), Error> {
    flush_with(Volume::flush)
}

fn flush_with(flush: fn(&mut Volume<Place>) -> Result<(), Error>) -> Result<(), Error> {
    let volumes: Vec<_> = without_interrupts(|| VOLUMES.lock().iter().filter_map(|(place, volume)| Some((*place, volume.clone()?))).collect());
    let mut result = Ok(());
    for (place, volume) in volumes {
        let mut volume = volume.lock();
        if let Err(why) = flush(&mut volume) {
            // Pulled out: there's nothing to write to any more.
            if !storage::disks().iter().flat_map(|disk| disk.places()).any(|(_, there)| there == place) {
                let gone = without_interrupts(|| VOLUMES.lock().extract_if(.., |(known, _)| *known == place).collect::<Vec<_>>());
                if !gone.is_empty() {
                    crate::serial_println!("[usb]   a stick was pulled out before everything was written to it");
                }
            } else {
                crate::serial_println!("[usb]   what was changed on a stick can't be written: {:?}", why);
            }
            result = result.and(Err(why));
        }
    }
    result
}

/// The thread that writes what's been changed.
pub fn flusher() -> ! {
    scheduler::set_current_name(b"usbflush");
    loop {
        let until = crate::time::uptime_nanos() + INTERVAL;
        while crate::time::uptime_nanos() < until {
            scheduler::Wait::new(&[], Some(until)).sleep();
        }
        let _ = flush_with(Volume::flush_quietly);
    }
}

/// A file or directory on a stick, as it was when it was looked up.
pub struct Found {
    pub item: Item,
    path: String,
    place: Place,
    volume: Arc<Shared>,
}

/// An open file.
pub struct File {
    number: u32,
    place: Place,
    volume: Arc<Shared>,
}

pub enum Look {
    /// /usb itself, with the volumes there are.
    Volumes(Vec<DirEntry>),
    Found(Found),
}

fn entry(name: &str, is_dir: bool) -> DirEntry {
    DirEntry { name: String::from(name), inode: 0, kind: if is_dir { crate::ext2::S_IFDIR } else { crate::ext2::S_IFREG } }
}

fn parts(path: &str) -> impl DoubleEndedIterator<Item = &str> {
    path.strip_prefix(PATH).unwrap_or(path).split('/').filter(|part| !part.is_empty())
}

/// The volume that's called `name`.
fn named(name: &str) -> Result<(Place, Arc<Shared>), Error> {
    let mut places = storage::disks().into_iter().flat_map(|disk| disk.places());
    let (_, place) = places.find(|(other, _)| other == name).ok_or(Error::NotFound)?;
    Ok((place, volume(place)?.ok_or(Error::NotFound)?))
}

/// Look up a path in /usb.
pub fn look(path: &str) -> Result<Look, Error> {
    let mut parts = parts(path);
    let Some(first) = parts.next() else {
        // (One that can't be read doesn't hide the others.)
        let places = storage::disks().into_iter().flat_map(|disk| disk.places());
        let volumes = places.filter(|(_, place)| matches!(volume(*place), Ok(Some(_))));
        return Ok(Look::Volumes(volumes.map(|(name, _)| entry(&name, true)).collect()));
    };
    let (place, volume) = named(first)?;
    let item = volume.lock().find(parts)?.item;
    Ok(Look::Found(Found { item, path: String::from(path), place, volume }))
}

/// For something that's changed by its name: the volume, the way to its
/// directory, and its name. ReadOnly for /usb itself, Busy for a volume.
fn way(path: &str) -> Result<(Place, Arc<Shared>, Vec<&str>, &str), Error> {
    may_change()?;
    let mut parts = parts(path);
    let first = parts.next().ok_or(Error::ReadOnly)?;
    let Some(name) = parts.next_back() else {
        return Err(if named(first).is_ok() { Error::Busy } else { Error::ReadOnly });
    };
    let (place, volume) = named(first)?;
    Ok((place, volume, parts.collect(), name))
}

/// Nothing there belongs to anybody, so only root may change it.
fn may_change() -> Result<(), Error> {
    if crate::cred::current().capable(crate::cred::CAP_DAC_OVERRIDE) { Ok(()) } else { Err(Error::AccessDenied) }
}

fn now() -> i64 {
    crate::time::now().0 as i64
}

/// Open a file to change it, and make it if `create` and it isn't there.
pub fn open(path: &str, create: bool, exclusive: bool, cut: bool) -> Result<File, Error> {
    let (place, volume, directory, name) = way(path).map_err(|why| if why == Error::Busy { Error::IsADirectory } else { why })?;
    let mut locked = volume.lock();
    let parent = locked.find(directory.into_iter())?;
    let found = match locked.find_in(&parent, name) {
        Ok(_) if exclusive => return Err(Error::AlreadyExists),
        Ok(found) if found.item.is_dir => return Err(Error::IsADirectory),
        Err(Error::NotFound) if create => locked.create(&parent, name, false, now())?,
        found => found?,
    };
    let number = locked.open(&found);
    drop(locked);
    let file = File { number, place, volume };
    if cut && found.item.size > 0 {
        file.set_size(0)?;
    }
    Ok(file)
}

pub fn make_directory(path: &str) -> Result<(), Error> {
    let (_, volume, directory, name) = way(path)?;
    let mut volume = volume.lock();
    let parent = volume.find(directory.into_iter())?;
    match volume.find_in(&parent, name) {
        Ok(_) => Err(Error::AlreadyExists),
        Err(Error::NotFound) => volume.create(&parent, name, true, now()).map(|_| ()),
        Err(why) => Err(why),
    }
}

/// Remove a file, or with `dir` an empty directory.
pub fn remove(path: &str, dir: bool) -> Result<(), Error> {
    let (_, volume, directory, name) = way(path)?;
    let mut volume = volume.lock();
    let found = volume.find(directory.into_iter().chain([name]))?;
    match (dir, found.item.is_dir) {
        (true, false) => Err(Error::NotADirectory),
        (false, true) => Err(Error::IsADirectory),
        _ => volume.remove(&found),
    }
}

/// Rename or move something. With `keep`, nothing is replaced.
pub fn rename(from: &str, to: &str, keep: bool) -> Result<(), Error> {
    let (from_place, volume, from_directory, from_name) = way(from)?;
    let (to_place, _, to_directory, to_name) = way(to)?;
    if from_place != to_place {
        return Err(Error::OtherFilesystem);
    }
    let mut volume = volume.lock();
    let from = volume.find(from_directory.into_iter().chain([from_name]))?;
    let parent = volume.find(to_directory.into_iter())?;
    let there = match volume.find_in(&parent, to_name) {
        Ok(_) if keep => return Err(Error::AlreadyExists),
        Ok(there) => Some(there),
        Err(Error::NotFound) => None,
        Err(why) => return Err(why),
    };
    volume.rename(&from, &parent, to_name, there.as_ref())
}

/// Change how something at `path` is described. There are no owners or
/// permissions to keep, only when it was last changed.
pub fn describe(path: &str, modified: Option<i64>) -> Result<(), Error> {
    may_change()?;
    match (look(path)?, modified) {
        (Look::Found(found), Some(modified)) => {
            let mut volume = found.volume.lock();
            let there = found.again(&mut volume)?;
            volume.set_modified(&there, modified)
        }
        _ => Ok(()),
    }
}

/// How full the volume is that `path` is on. None for /usb itself.
pub fn usage(path: &str) -> Result<Option<(fat::Kind, Usage)>, Error> {
    let Some(first) = parts(path).next() else { return Ok(None) };
    let (_, volume) = named(first)?;
    let mut volume = volume.lock();
    let usage = volume.usage()?;
    Ok(Some((volume.kind, usage)))
}

/// Lines for /proc/mounts.
pub fn mounts() -> String {
    let Ok(Look::Volumes(volumes)) = look("") else { return String::new() };
    let line = |entry: DirEntry| {
        let (_, volume) = named(&entry.name).ok()?;
        let kind = if volume.lock().kind == fat::Kind::ExFat { "exfat" } else { "vfat" };
        Some(alloc::format!("/dev/usb/{0} {PATH}/{0} {kind} rw 0 0\n", entry.name))
    };
    volumes.into_iter().filter_map(line).collect()
}

impl Found {
    /// Look it up again, now that nobody else can change the volume.
    fn again(&self, volume: &mut Volume<Place>) -> Result<fat::Found, Error> {
        volume.find(parts(&self.path).skip(1))
    }

    /// What's in it, if it's a directory.
    pub fn list(&self) -> Result<Vec<DirEntry>, Error> {
        let mut entries = Vec::new();
        let mut volume = self.volume.lock();
        let there = self.again(&mut volume)?;
        volume.list(&there.item, |name, item| {
            entries.push(entry(name, item.is_dir));
            true
        })?;
        Ok(entries)
    }

    /// Linux's number for the partition it's on.
    pub fn device(&self) -> u64 {
        crate::file::makedev(8, self.place.minor)
    }

    pub fn open(self) -> Result<File, Error> {
        let mut volume = self.volume.lock();
        let there = self.again(&mut volume)?;
        let number = volume.open(&there);
        drop(volume);
        Ok(File { number, place: self.place, volume: self.volume })
    }
}

impl File {
    pub fn device(&self) -> u64 {
        crate::file::makedev(8, self.place.minor)
    }

    /// As it is now, whoever has changed it.
    pub fn item(&self) -> Result<Item, Error> {
        self.volume.lock().item(self.number)
    }

    pub fn read(&self, at: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        self.volume.lock().read(self.number, at, buffer)
    }

    /// Write from byte `at` on, or at its end. How much, and where that
    /// ended.
    pub fn write(&self, at: Option<u64>, data: &[u8]) -> Result<(usize, u64), Error> {
        let mut volume = self.volume.lock();
        let at = match at {
            Some(at) => at,
            None => volume.item(self.number)?.size,
        };
        let count = volume.write(self.number, at, data, now())?;
        Ok((count, at + count as u64))
    }

    pub fn set_size(&self, size: u64) -> Result<(), Error> {
        self.volume.lock().set_size(self.number, size, now())
    }

    pub fn sync(&self) -> Result<(), Error> {
        self.volume.lock().flush()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        // (What fails here is told to whoever writes next.)
        let _ = self.volume.lock().close(self.number);
    }
}
