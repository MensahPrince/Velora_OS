//! Copies of what isn't saved yet. If the program or the PC stops before it
//! is, the text can be had back from its copy the next time.
//!
//! A copy says which file it's of, and then has the text:
//! `meridian 1 LENGTH\n`, the path with that LENGTH in bytes, `\n`, the text.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const START: &str = "meridian 1 ";

fn folder() -> PathBuf {
    crate::files::trash().with_file_name("meridian")
}

/// The copy that a window has of its text.
pub struct Keeper {
    place: PathBuf,
    there: bool,
}

impl Default for Keeper {
    fn default() -> Keeper {
        // (The number of the process says whether it's still there, and the time
        // that it's this one: numbers come again.)
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        Keeper { place: folder().join(format!("{}-{time}", std::process::id())), there: false }
    }
}

impl Keeper {
    /// `path` is the file that it's of, if it has one.
    pub fn keep(&mut self, path: Option<&Path>, lines: &[String]) -> io::Result<()> {
        let folder = self.place.parent().unwrap_or(Path::new("/"));
        fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
        let path = path.map_or(&[][..], |path| path.as_os_str().as_bytes());
        let new = self.place.with_extension("new");
        // (Only for whoever wrote it.)
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&new)?;
        let start = [format!("{START}{}\n", path.len()).as_bytes(), path, b"\n"].concat();
        file.write_all(&[&start, lines.join("\n").as_bytes()].concat())?;
        file.sync_all()?;
        fs::rename(&new, &self.place)?;
        self.there = true;
        Ok(())
    }

    pub fn forget(&mut self) {
        if std::mem::take(&mut self.there) {
            let _ = fs::remove_file(&self.place);
        }
    }

    /// Those that others have left behind, of this file or of none, the newest
    /// first.
    pub fn find(&self, path: Option<&Path>) -> Vec<Kept> {
        let all = fs::read_dir(folder()).into_iter().flatten().flatten().map(|one| one.path());
        let mut found: Vec<Kept> = all.filter(|place| *place != self.place && !is_in_use(place)).filter_map(|place| read(place, path)).collect();
        found.sort_by_key(|kept| std::cmp::Reverse(kept.when));
        found
    }
}

/// A copy that was left behind.
#[derive(Debug)]
pub struct Kept {
    place: PathBuf,
    pub text: String,
    /// When it was made, in seconds after 1970 began.
    pub when: i64,
}

impl Kept {
    pub fn throw_away(self) {
        let _ = fs::remove_file(&self.place);
    }
}

/// Whether the program that made it is still there.
fn is_in_use(place: &Path) -> bool {
    let name = place.file_name().unwrap_or_default().to_string_lossy();
    let number = name.split('-').next().unwrap_or("");
    number != std::process::id().to_string() && fs::read(format!("/proc/{number}/cmdline")).is_ok_and(|words| words.split(|byte| *byte == 0).next().is_some_and(|name| name.ends_with(b"meridian")))
}

fn read(place: PathBuf, wanted: Option<&Path>) -> Option<Kept> {
    // (One that was never finished is as good as none.)
    if place.extension().is_some() {
        return None;
    }
    let bytes = fs::read(&place).ok()?;
    let rest = bytes.strip_prefix(START.as_bytes())?;
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let length: usize = std::str::from_utf8(&rest[..end]).ok()?.parse().ok()?;
    let rest = &rest[end + 1..];
    let (path, text) = (rest.get(..length)?, rest.get(length..)?.strip_prefix(b"\n")?);
    if wanted.map_or(&[][..], |path| path.as_os_str().as_bytes()) != path {
        return None;
    }
    let text = String::from_utf8(text.to_vec()).ok()?;
    let when = fs::metadata(&place).ok()?.mtime();
    Some(Kept { place, text, when })
}

#[test]
fn finds_what_was_left_behind() {
    let place = std::env::temp_dir().join(format!("meridian-kept-{}", std::process::id()));
    let _ = fs::remove_dir_all(&place);
    let keeper = |name: &str| Keeper { place: place.join(name), there: false };
    let of = |path: Option<&str>| {
        let all = fs::read_dir(&place).unwrap().flatten().map(|one| one.path());
        all.filter_map(|one| read(one, path.map(Path::new))).map(|kept| kept.text).collect::<Vec<_>>()
    };
    let lines = |text: &str| text.split('\n').map(String::from).collect::<Vec<_>>();
    let (mut one, mut other) = (keeper("1-1"), keeper("2-2"));
    one.keep(Some(Path::new("/a\nb")), &lines("first\n")).unwrap();
    one.keep(Some(Path::new("/a\nb")), &lines("x\n\ny")).unwrap();
    other.keep(None, &lines("")).unwrap();
    fs::write(place.join("3-3"), "meridian 1 99\n/a").unwrap();
    assert_eq!((of(Some("/a\nb")), of(None), of(Some("/a"))), (vec!["x\n\ny".to_string()], vec![String::new()], vec![]));
    one.forget();
    assert!(of(Some("/a\nb")).is_empty());
    assert_eq!(fs::metadata(place.join("2-2")).unwrap().mode() & 0o777, 0o600);
    fs::remove_dir_all(&place).unwrap();
}
