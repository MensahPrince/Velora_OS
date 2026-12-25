//! Looking for files by their names, in a folder and all that are in it. It's
//! done in a thread of its own, the nearest folders first, and can be stopped.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use crate::files::{self, Entry, shown};
use crate::text;

/// Nobody looks through more than that.
pub const MOST: usize = 1000;

#[derive(Default)]
struct Shared {
    found: Mutex<Vec<Entry>>,
    done: AtomicBool,
    stop: AtomicBool,
}

pub struct Search {
    shared: Arc<Shared>,
    pub since: Instant,
}

impl Search {
    /// `hidden`: whether those whose names begin with a dot count.
    pub fn start(folder: &Path, words: &str, hidden: bool) -> Search {
        let shared = Arc::new(Shared::default());
        let (its, folder, words) = (shared.clone(), folder.to_path_buf(), words.to_string());
        let thread = thread::Builder::new().spawn(move || {
            look(&folder, &words, hidden, &its);
            its.done.store(true, Relaxed);
        });
        if thread.is_err() {
            shared.done.store(true, Relaxed);
        }
        Search { shared, since: Instant::now() }
    }

    /// Whether that's all. (Asked before `found`, nothing is missed.)
    pub fn is_done(&self) -> bool {
        self.shared.done.load(Relaxed)
    }

    /// What has been found so far.
    pub fn found(&self) -> Vec<Entry> {
        self.shared.found.lock().map(|found| found.clone()).unwrap_or_default()
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
    }
}

fn look(folder: &Path, words: &str, hidden: bool, shared: &Shared) {
    // (What's thrown away isn't looked for, unless one is there.)
    let trash = files::trash();
    let left_out = |path: &Path| files::is_told(path) && !files::is_told(folder) || path == trash;
    let mut folders = VecDeque::from([folder.to_path_buf()]);
    let mut count = 0;
    while let Some(folder) = folders.pop_front() {
        // (Those one mayn't look into are passed over.)
        for one in fs::read_dir(&folder).into_iter().flatten().flatten() {
            if shared.stop.load(Relaxed) {
                return;
            }
            let path = one.path();
            let name = shown(&path);
            if !hidden && name.starts_with('.') || left_out(&path) {
                continue;
            }
            if fits(&name, words)
                && let Some(entry) = files::entry(path.clone())
                && let Ok(mut found) = shared.found.lock()
            {
                found.push(entry);
                count += 1;
                if count == MOST {
                    return;
                }
            }
            // (Links aren't followed: they may lead around in a circle.)
            if one.file_type().is_ok_and(|kind| kind.is_dir()) {
                folders.push_back(path);
            }
        }
    }
}

/// Whether each of the words is somewhere in a name. Capitals don't matter.
pub fn fits(name: &str, words: &str) -> bool {
    words.split_whitespace().all(|word| !text::find_in(name, word).is_empty())
}

/// Where in the name they are, in order, and none in another.
pub fn marks(name: &str, words: &str) -> Vec<(usize, usize)> {
    let mut all: Vec<(usize, usize)> = words.split_whitespace().flat_map(|word| text::find_in(name, word)).collect();
    all.sort();
    let mut marks: Vec<(usize, usize)> = Vec::new();
    for (from, to) in all {
        match marks.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => marks.push((from, to)),
        }
    }
    marks
}

#[test]
fn finds_by_all_words() {
    assert!(fits("Meeting-Notes.md", "note") && fits("Meeting-Notes.md", " notes MEET ") && !fits("Meeting-Notes.md", "note x"));
    assert_eq!(marks("ananas note", "ana nan note"), [(0, 4), (7, 11)]);
    let place = std::env::temp_dir().join(format!("search-{}", std::process::id()));
    let _ = fs::remove_dir_all(&place);
    fs::create_dir_all(place.join("a/notes/deep")).unwrap();
    fs::create_dir_all(place.join(".secret")).unwrap();
    for name in ["Note.txt", "a/other", "a/notes/deep/my note", ".secret/note"] {
        fs::write(place.join(name), "x").unwrap();
    }
    std::os::unix::fs::symlink(&place, place.join("a/notes/around")).unwrap();
    let find = |words: &str, hidden: bool| {
        let search = Search::start(&place, words, hidden);
        while !search.is_done() {
            thread::sleep(std::time::Duration::from_millis(1));
        }
        search.found().iter().map(|entry| entry.path.strip_prefix(&place).unwrap().to_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(find("note", false), ["Note.txt", "a/notes", "a/notes/deep/my note"]);
    assert_eq!(find("NOTE", true).len(), 4);
    assert!(find("nothing", true).is_empty());
    let none = place.join("not there");
    assert!(Search::start(&none, "a", true).found().is_empty());
    fs::remove_dir_all(&place).unwrap();
}
