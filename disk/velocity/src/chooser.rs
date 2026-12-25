//! The window in which one says which file is to be opened, or where one is to
//! be saved and as what. It floats over a program's own window: that passes on
//! the keys and the mouse, and does what `Said` says.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::field::{Did, Field};
use crate::files::{self, By, Entry, Kind, shown, size, why};
use crate::font::{self, BODY, LARGE, NOTE, TITLE};
use crate::icon::{self, Icon};
use crate::parts::{self, Height, State};
use crate::picture::{Area, Picture, mix};
use crate::server::look::draw_panel;
use crate::style::{Palette, ROUND_BUTTON};
use crate::terminal::keys::{CONTROL, SHIFT, character};

const WIDTH: i32 = 580;
const HEIGHT: i32 = 440;
const SIDE: i32 = 136;
const ROW: i32 = 32;
const DOUBLE: Duration = Duration::from_millis(400);

/// What came of a key or a press.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Said {
    Nothing,
    Cancel,
    Take(PathBuf),
    /// See `field::Did`. What's to be pasted is given to `insert`.
    Copy(String),
    Paste,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Hit {
    Go(PathBuf),
    Up,
    Thing(usize),
    Name(Area),
    Bar,
    Cancel,
    Take,
}

pub struct Chooser {
    folder: PathBuf,
    entries: Vec<Entry>,
    /// Why there are none; or why the name can't be taken.
    trouble: Option<String>,
    fault: Option<String>,
    chosen: Option<usize>,
    shift: i32,
    /// If something is to be saved: as what.
    name: Option<Field>,
    /// Whether they're text, of those that were seen.
    texts: HashMap<PathBuf, bool>,
    last: Option<(usize, Instant)>,
    hits: Vec<(Area, Hit)>,
    list: Area,
    pulling: Option<Hit>,
}

impl Chooser {
    pub fn to_open(folder: &Path) -> Chooser {
        let mut new = Chooser {
            folder: PathBuf::new(),
            entries: Vec::new(),
            trouble: None,
            fault: None,
            chosen: None,
            shift: 0,
            name: None,
            texts: HashMap::new(),
            last: None,
            hits: Vec::new(),
            list: Area::new(0, 0, 1, ROW),
            pulling: None,
        };
        new.go(folder.to_path_buf());
        new
    }

    /// `name` is what it's called if one doesn't say otherwise.
    pub fn to_save(folder: &Path, name: &str) -> Chooser {
        let mut field = Field::new(200);
        field.insert(name);
        field.choose(0, files::stem(name, false));
        Chooser { name: Some(field), ..Chooser::to_open(folder) }
    }

    pub fn is_for_saving(&self) -> bool {
        self.name.is_some()
    }

    fn go(&mut self, folder: PathBuf) {
        // (The nearest one that's there.)
        let folder = folder.ancestors().find(|folder| folder.is_dir()).unwrap_or(Path::new("/")).to_path_buf();
        let found = files::list(&folder, false);
        self.trouble = found.as_ref().err().map(why);
        self.entries = found.unwrap_or_default();
        files::sort(&mut self.entries, By::Name, false);
        (self.folder, self.chosen, self.shift, self.last, self.fault) = (folder, None, 0, None, None);
    }

    fn up(&mut self) {
        if let Some(above) = self.folder.parent().map(Path::to_path_buf) {
            let old = std::mem::take(&mut self.folder);
            self.go(above);
            let index = self.entries.iter().position(|entry| entry.path == old);
            self.choose(index);
        }
    }

    fn most(&self) -> i32 {
        (self.entries.len() as i32 * ROW - self.list.height()).max(0)
    }

    fn choose(&mut self, index: Option<usize>) {
        self.chosen = index;
        if let Some(index) = index {
            let top = index as i32 * ROW;
            self.shift = self.shift.max(top + ROW - self.list.height()).min(top).clamp(0, self.most());
        }
    }

    /// One was chosen by a person, so its name may be the one that's wanted.
    fn pick(&mut self, index: usize) {
        self.choose(Some(index));
        let entry = &self.entries[index];
        if let (Some(field), false) = (&mut self.name, entry.folder) {
            field.choose_all();
            field.insert(&entry.name);
            field.choose(0, files::stem(&entry.name, false));
            self.fault = None;
        }
    }

    /// Whether it can be opened, as far as one can tell from how it begins.
    fn is_text(&mut self, index: usize) -> bool {
        let entry = &self.entries[index];
        // (Reading what the system tells there may have to wait for something.)
        let told = ["/proc", "/sys", "/dev"].iter().any(|place| entry.path.starts_with(place));
        entry.folder || *self.texts.entry(entry.path.clone()).or_insert_with(|| told || files::kind(&entry.path).map_or(true, |kind| kind == Kind::Text))
    }

    fn take(&mut self) -> Said {
        if let Some(entry) = self.chosen.map(|index| &self.entries[index]).filter(|entry| entry.folder) {
            self.go(entry.path.clone());
            return Said::Nothing;
        }
        let Some(name) = self.name.as_ref().map(|field| field.text().to_string()) else {
            let chosen = self.chosen;
            return match chosen {
                Some(index) if self.is_text(index) => Said::Take(self.entries[index].path.clone()),
                _ => Said::Nothing,
            };
        };
        // (That it's taken is for the program to ask about.)
        self.fault = files::fault(&self.folder, &name, Some(name.as_ref()));
        if self.fault.is_some() {
            return Said::Nothing;
        }
        let path = self.folder.join(&name);
        if path.is_dir() {
            self.go(path);
            return Said::Nothing;
        }
        Said::Take(path)
    }

    pub fn key(&mut self, code: u32, held: u32) -> Said {
        let count = self.entries.len();
        let page = (self.list.height() / ROW).max(1) as usize;
        let step = |by: isize| (count > 0).then(|| self.chosen.map_or(0, |index| index.saturating_add_signed(by).min(count - 1)));
        let to = match code {
            ESCAPE => return Said::Cancel,
            ENTER | ENTER_TOO => return self.take(),
            UP => step(-1),
            DOWN => step(1),
            PAGE_UP => step(-(page as isize)),
            PAGE_DOWN => step(page as isize),
            _ => {
                if let Some(field) = &mut self.name {
                    let did = field.key(code, held);
                    if matches!(did, Did::Changed | Did::Cut(_)) {
                        // It's about this name now.
                        (self.chosen, self.fault) = (None, None);
                    }
                    return match did {
                        Did::Copy(text) | Did::Cut(text) => Said::Copy(text),
                        Did::Paste => Said::Paste,
                        _ => Said::Nothing,
                    };
                }
                if code == BACKSPACE {
                    self.up();
                } else if held & CONTROL == 0
                    && let Some(letter) = character(code, held & !SHIFT)
                {
                    // The next one that begins with it.
                    let from = self.chosen.map_or(0, |index| index + 1);
                    let found = (0..count).map(|step| (from + step) % count).find(|&index| self.entries[index].name.to_lowercase().starts_with(letter));
                    if found.is_some() {
                        self.choose(found);
                    }
                }
                return Said::Nothing;
            }
        };
        if let Some(index) = to {
            self.pick(index);
        }
        Said::Nothing
    }

    pub fn insert(&mut self, text: &str) {
        if let Some(field) = &mut self.name {
            field.insert(text);
            (self.chosen, self.fault) = (None, None);
        }
    }

    pub fn press(&mut self, x: i32, y: i32, held: u32) -> Said {
        let hit = self.hits.iter().rev().find(|(area, _)| area.has(x, y)).map(|(_, hit)| hit.clone());
        match hit {
            Some(Hit::Go(folder)) => self.go(folder),
            Some(Hit::Up) => self.up(),
            Some(Hit::Cancel) => return Said::Cancel,
            Some(Hit::Take) => return self.take(),
            Some(Hit::Thing(index)) if index < self.entries.len() => {
                let twice = self.last.take().is_some_and(|(last, when)| last == index && when.elapsed() < DOUBLE);
                self.pick(index);
                if twice {
                    return self.take();
                }
                self.last = Some((index, Instant::now()));
            }
            Some(Hit::Name(area)) => {
                if let Some(field) = &mut self.name {
                    field.press(x - area.left, held & SHIFT != 0);
                }
                self.pulling = Some(Hit::Name(area));
            }
            Some(Hit::Bar) => {
                self.pulling = Some(Hit::Bar);
                self.pull(x, y);
            }
            _ => {}
        }
        Said::Nothing
    }

    /// The mouse is here, with the button down.
    pub fn pull(&mut self, x: i32, y: i32) {
        match (&self.pulling, &mut self.name) {
            (Some(Hit::Name(area)), Some(field)) => field.press(x - area.left, true),
            (Some(Hit::Bar), _) => {
                let down = (y - self.list.top) as i64 * (self.entries.len() as i64 * ROW as i64) / self.list.height().max(1) as i64;
                self.shift = (down as i32 - self.list.height() / 2).clamp(0, self.most());
            }
            _ => {}
        }
    }

    pub fn let_go(&mut self) {
        self.pulling = None;
    }

    pub fn wheel(&mut self, up: i32) {
        self.shift = (self.shift - up.signum() * 2 * ROW).clamp(0, self.most());
    }

    pub fn draw(&mut self, to: &mut Picture, mouse: Option<(i32, i32)>, pressed: bool, palette: &Palette) {
        let whole = to.whole();
        let (width, height) = (WIDTH.min(whole.width() - 16), HEIGHT.min(whole.height() - 16));
        let area = Area::new((whole.width() - width) / 2, (whole.height() - height) / 2, width, height);
        parts::float(to, area, Height::Far, palette);
        let palette = Palette { ground: palette.floating(), ..*palette };
        let mut hits = Vec::new();
        let state = |area: Area, chosen: bool| {
            let on = mouse.is_some_and(|(x, y)| area.has(x, y));
            State { on, chosen, pressed: on && pressed, reached: false }
        };
        let middle = |area: Area, line: i32| area.top + (area.height() - line) / 2;
        font::write(to, area.left + 16, area.top + 16, if self.name.is_some() { "Save as" } else { "Open a file" }, LARGE, palette.words, area);

        // Places at the side.
        let home = files::home();
        let mut places: Vec<(&Icon, String, PathBuf)> = vec![(&icon::HOME, "Home".into(), home.clone())];
        for (icon, name) in [(&icon::DOCUMENT, "Documents"), (&icon::DOWNLOAD, "Downloads"), (&icon::PICTURE, "Pictures")] {
            places.push((icon, name.into(), home.join(name)));
        }
        places.push((&icon::DISK, "Velora".into(), "/".into()));
        for (row, (icon, name, path)) in places.into_iter().filter(|(.., path)| path.is_dir()).enumerate() {
            let place = Area::new(area.left + 16, area.top + 56 + row as i32 * ROW, SIDE, ROW);
            let chosen = path == self.folder;
            let state = state(place, chosen);
            if chosen || state.on {
                draw_panel(to, place, ROUND_BUTTON, if chosen { palette.soft } else { palette.sunk }, 255, area);
            }
            icon::draw(to, Area::new(place.left + 8, place.top + 8, 16, 16), icon, palette.accent, area);
            font::write(to, place.left + 36, middle(place, 20), &name, if chosen { TITLE } else { BODY }, palette.words, area);
            hits.push((place, Hit::Go(path)));
        }

        // Where one is, and the way up.
        let left = area.left + 16 + SIDE + 12;
        let head = Area { left, right: area.right - 16, top: area.top + 56, bottom: area.top + 56 + ROW };
        let up = Area { right: left + ROW, ..head };
        parts::icon_button(to, up, &icon::UP, state(up, false), self.folder.parent().is_some(), &palette, area);
        hits.push((up, Hit::Up));
        let here = if self.folder == home { "Home".into() } else if self.folder == Path::new("/") { "Velora".into() } else { shown(&self.folder) };
        font::write(to, left + 40, middle(head, 20), &font::shortened(&here, TITLE, head.width() - 48), TITLE, palette.words, area);

        // What's in it: only what can be seen.
        self.list = Area { top: head.bottom + 4, bottom: area.bottom - 64, ..head };
        self.shift = self.shift.clamp(0, self.most());
        let list = self.list.within(area);
        if self.entries.is_empty() {
            let words = self.trouble.clone().unwrap_or("Nothing in here yet".into());
            font::write_in(to, list, &font::shortened(&words, BODY, list.width()), BODY, palette.faint, list);
        }
        let first = (self.shift / ROW) as usize;
        for index in first..self.entries.len() {
            let row = Area::new(list.left, list.top + index as i32 * ROW - self.shift, list.width() - 12, ROW);
            if row.top >= list.bottom {
                break;
            }
            // (When something is saved, the others are only to see what's there.)
            let usable = self.is_text(index);
            let entry = &self.entries[index];
            let chosen = self.chosen == Some(index);
            if chosen || state(row.within(list), false).on {
                draw_panel(to, row, ROUND_BUTTON, if chosen { palette.soft } else { palette.sunk }, 255, list);
            }
            let faint = mix(palette.ground, palette.words, 110);
            let (words, sign) = if usable { (palette.words, palette.accent) } else { (faint, faint) };
            icon::draw(to, Area::new(row.left + 8, row.top + 8, 16, 16), if entry.folder { &icon::FOLDER_SIGN } else { &icon::DOCUMENT }, sign, list);
            let note = if entry.folder { String::new() } else if usable { size(entry.size) } else { "not text".into() };
            let note_left = row.right - 8 - font::width(&note, NOTE);
            font::write(to, note_left, middle(row, 16), &note, NOTE, if usable { palette.faint } else { faint }, list);
            let style = if chosen { TITLE } else { BODY };
            font::write(to, row.left + 36, middle(row, 20), &font::shortened(&entry.name, style, note_left - row.left - 48), style, words, list);
            hits.push((row.within(list), Hit::Thing(index)));
        }
        let track = Area { left: list.right - 6, ..list };
        if let Some(bar) = parts::scrollbar(track, self.shift, self.entries.len() as i32 * ROW, list.height()) {
            draw_panel(to, bar, 3, mix(palette.ground, palette.words, 70), 255, list);
            hits.push((Area { left: list.right - 12, ..list }, Hit::Bar));
        }

        // What's to be done.
        let (word, bottom) = (if self.name.is_some() { "Save" } else { "Open" }, area.bottom - 16);
        let main = Area { left: area.right - 16 - font::width(word, TITLE) - 32, right: area.right - 16, top: bottom - ROW, bottom };
        let cancel = Area { left: main.left - 8 - font::width("Cancel", BODY) - 32, right: main.left - 8, ..main };
        // (What can be pressed is in the main colour only if it does something.)
        let ready = self.name.is_some() || self.chosen.is_some_and(|index| self.is_text(index));
        parts::button(to, main, word, state(main, ready), &palette, area);
        parts::button(to, cancel, "Cancel", state(cancel, false), &palette, area);
        hits.extend([(main, Hit::Take), (cancel, Hit::Cancel)]);
        if let Some(field) = &mut self.name {
            let place = Area { left: area.left + 16, right: cancel.left - 12, ..main };
            let colour = if self.fault.is_some() { palette.danger } else { palette.accent };
            draw_panel(to, place.grown(2), ROUND_BUTTON + 2, colour, 255, area);
            draw_panel(to, place, ROUND_BUTTON, palette.sunk, 255, area);
            let inner = place.grown(-12);
            let inner = Area { top: place.top, bottom: place.bottom, ..inner };
            field.set_room(inner.width());
            field.draw(to, inner, "Name", &palette, area);
            hits.push((place, Hit::Name(inner)));
            if let Some(fault) = &self.fault {
                let words = font::shortened(fault, NOTE, area.width() - 32);
                font::write(to, place.left, place.top - 22, &words, NOTE, palette.danger, area);
            }
        }
        self.hits = hits;
    }
}

const ESCAPE: u32 = 1;
const BACKSPACE: u32 = 14;
const ENTER: u32 = 28;
const ENTER_TOO: u32 = 96;
const UP: u32 = 103;
const PAGE_UP: u32 = 104;
const DOWN: u32 = 108;
const PAGE_DOWN: u32 = 109;

#[test]
fn goes_through_folders() {
    let place = std::env::temp_dir().join(format!("chooser-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&place);
    std::fs::create_dir_all(place.join("letters")).unwrap();
    for (name, bytes) in [("a.txt", &b"a"[..]), ("b.png", b"\x89PNG\0")] {
        std::fs::write(place.join(name), bytes).unwrap();
    }
    let place = std::fs::canonicalize(place).unwrap();
    let mut open = Chooser::to_open(&place);
    let mut keys = |codes: &[u32]| codes.iter().map(|&code| open.key(code, 0)).last().unwrap();
    // Into the folder and out again, where it's chosen; then the text; a
    // picture can't be opened.
    assert_eq!(keys(&[ENTER, DOWN, ENTER, BACKSPACE, DOWN, ENTER]), Said::Take(place.join("a.txt")));
    assert_eq!(keys(&[48, ENTER]), Said::Nothing);
    assert_eq!(keys(&[ESCAPE]), Said::Cancel);
    let mut save = Chooser::to_save(&place.join("letters/no"), "new.txt");
    assert_eq!(save.key(ENTER, 0), Said::Take(place.join("letters/new.txt")));
    // The name's stem is chosen, so it's typed over; "a/" isn't a name.
    save.key(30, 0);
    assert_eq!(save.key(ENTER, 0), Said::Take(place.join("letters/a.txt")));
    save.insert("/");
    assert_eq!((save.key(ENTER, 0), save.fault.is_some()), (Said::Nothing, true));
    save.draw(&mut Picture::new(700, 500), None, false, &Palette::of(&Default::default()));
    std::fs::remove_dir_all(&place).unwrap();
}
