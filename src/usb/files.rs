// ============================================================
// usb/files.rs
// /usb: the files on what's plugged in. Each volume that src/fat.rs can
// read is a directory there, by the name it has in /dev/usb, for as long as
// it's plugged in. Nothing has to be mounted, and nothing can be changed.
//
// Volumes are looked at when somebody looks, and remembered by the disk's
// number, which no other disk ever gets.
// ============================================================

use super::storage::{self, Place};
use crate::error::Error;
use crate::fat::{self, Item, Source, Volume};
use crate::fs::DirEntry;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

pub const PATH: &str = "/usb";

impl Source for Place {
    fn read(&self, at: u64, buffer: &mut [u8]) -> Result<(), Error> {
        if Place::read(self, at, buffer)? == buffer.len() { Ok(()) } else { Err(Error::DeviceFailed) }
    }
}

/// The places looked at so far, and the volume if there is one.
static VOLUMES: Mutex<Vec<(Place, Option<Arc<Volume>>)>> = Mutex::new(Vec::new());

fn volume(place: Place) -> Result<Option<Arc<Volume>>, Error> {
    let known = without_interrupts(|| VOLUMES.lock().iter().find(|(known, _)| *known == place).map(|(_, volume)| volume.clone()));
    if let Some(volume) = known {
        return Ok(volume);
    }
    let volume = fat::open(&place, place.bytes())?.map(Arc::new);
    // Forget those that have been pulled out.
    let there: Vec<Place> = storage::disks().iter().flat_map(|disk| disk.places()).map(|(_, place)| place).collect();
    let gone: Vec<_> = without_interrupts(|| {
        let mut volumes = VOLUMES.lock();
        volumes.push((place, volume.clone()));
        volumes.extract_if(.., |(place, _)| !there.contains(place)).collect()
    });
    drop(gone);
    Ok(volume)
}

/// A file or directory on a stick.
pub struct Found {
    pub item: Item,
    place: Place,
    volume: Arc<Volume>,
}

/// An open file.
pub struct File {
    found: Found,
    file: fat::File,
}

pub enum Look {
    /// /usb itself, with the volumes there are.
    Volumes(Vec<DirEntry>),
    Found(Found),
}

fn entry(name: &str, is_dir: bool) -> DirEntry {
    DirEntry { name: String::from(name), inode: 0, kind: if is_dir { crate::ext2::S_IFDIR } else { crate::ext2::S_IFREG } }
}

/// Look up `rest`, a path in /usb.
pub fn look(rest: &str) -> Result<Look, Error> {
    let places = storage::disks().into_iter().flat_map(|disk| disk.places());
    let mut parts = rest.split('/').filter(|part| !part.is_empty());
    let Some(first) = parts.next() else {
        // (One that can't be read doesn't hide the others.)
        let volumes = places.filter(|(_, place)| matches!(volume(*place), Ok(Some(_))));
        return Ok(Look::Volumes(volumes.map(|(name, _)| entry(&name, true)).collect()));
    };
    let mut places = places;
    let (_, place) = places.find(|(name, _)| name == first).ok_or(Error::NotFound)?;
    let volume = volume(place)?.ok_or(Error::NotFound)?;
    let item = volume.find(&place, parts)?;
    Ok(Look::Found(Found { item, place, volume }))
}

impl Found {
    /// What's in it, if it's a directory.
    pub fn list(&self) -> Result<Vec<DirEntry>, Error> {
        let mut entries = Vec::new();
        self.volume.list(&self.place, &self.item, |name, item| {
            entries.push(entry(name, item.is_dir));
            true
        })?;
        Ok(entries)
    }

    /// Linux's number for the partition it's on.
    pub fn device(&self) -> u64 {
        crate::file::makedev(8, self.place.minor)
    }

    pub fn open(self) -> File {
        File { file: fat::File::new(self.item), found: self }
    }
}

impl File {
    pub fn found(&self) -> &Found {
        &self.found
    }

    pub fn read(&mut self, at: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        self.file.read(&self.found.volume, &self.found.place, at, buffer)
    }
}
