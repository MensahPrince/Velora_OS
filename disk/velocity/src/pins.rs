//! The folders that a person has pinned to the side of Equinox: a file with a
//! line for each, written as in the Trash's files.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::files::{self, escaped, unescaped};

pub fn place() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|place| place.is_absolute());
    config.unwrap_or_else(|| files::home().join(".config")).join("equinox/pins")
}

fn read(text: &str) -> Vec<PathBuf> {
    let mut pins = Vec::new();
    for path in text.lines().map(unescaped).filter(|path| path.is_absolute()) {
        if !pins.contains(&path) {
            pins.push(path);
        }
    }
    pins
}

fn text(pins: &[PathBuf]) -> String {
    pins.iter().map(|path| escaped(path) + "\n").collect()
}

/// All of them, also those that aren't there now: they may be on a stick.
pub fn load() -> Vec<PathBuf> {
    fs::read_to_string(place()).map(|text| read(&text)).unwrap_or_default()
}

pub fn save(pins: &[PathBuf]) -> io::Result<()> {
    let place = place();
    let new = place.with_extension(format!("new-{}", std::process::id()));
    if let Some(folder) = place.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(&new, text(pins))?;
    fs::rename(&new, &place)
}

/// A folder is elsewhere now, or has another name: so are the pinned ones in
/// it. Says whether that makes a difference.
pub fn follow(pins: &mut [PathBuf], from: &Path, to: &Path) -> bool {
    let mut different = false;
    for pin in pins {
        if let Ok(rest) = pin.strip_prefix(from) {
            *pin = if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
            different = true;
        }
    }
    different
}

#[test]
fn there_and_back() {
    let mut pins = vec![PathBuf::from("/root/my\nprojects ü"), PathBuf::from("/usb/1/x%20")];
    assert_eq!(read(&text(&pins)), pins);
    assert_eq!(read("/a\n/a\nb\n\n/x/../y\n"), [PathBuf::from("/a")]);
    assert!(!follow(&mut pins, Path::new("/roo"), Path::new("/b")));
    assert!(follow(&mut pins, Path::new("/usb/1"), Path::new("/c")) && pins[1] == Path::new("/c/x%20"));
    assert!(follow(&mut pins, Path::new("/c/x%20"), Path::new("/d")) && pins[1] == Path::new("/d"));
}
