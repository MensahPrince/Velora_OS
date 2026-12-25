//! The dock at the bottom: the button for the menu, and the programs. Those
//! that are open have a line under them. While a window fills the screen it's
//! away, and comes when the pointer goes to the bottom edge.

use std::time::{Duration, Instant};

use super::look;
use super::panels::{MARGIN, Wish};
use super::windows::{Grab, LEFT_BUTTON, MIDDLE_BUTTON, Mode};
use super::{ClientId, Desktop};
use crate::font::{self, NOTE};
use crate::icon::Sign;
use crate::picture::{Area, Picture, mix};
use crate::settings::Settings;
use crate::style::{Palette, ROUND_BUTTON};

/// Those that are always on it, by what their windows go by.
const ALWAYS: [&str; 6] = ["equinox", "meridian", "terminal", "Neovim", "drawpad", "settings"];

/// Beside a program's sign, over it, and under it, where the line is.
const BESIDE: i32 = 8;
const OVER: i32 = 6;
const UNDER: i32 = 10;
const PADDING: (i32, i32) = (8, 4);
const GAP: i32 = 4;
/// Between the menu's button and the programs.
const LINE: (i32, i32) = (1, 4);
/// With many, they get smaller. With more than there's room for then, the
/// last ones aren't on it.
const SMALLEST: i32 = 28;

const TIME: Duration = Duration::from_millis(180);

fn sign_size(settings: &Settings) -> i32 {
    [28, 36, 44][settings.dock]
}

pub fn height(settings: &Settings) -> i32 {
    PADDING.1 * 2 + OVER + sign_size(settings) + UNDER
}

/// Whether it's there, and on its way.
pub(super) struct Slide {
    away: bool,
    /// How far down it was, of 1, when it began to move.
    from: f32,
    since: Option<Instant>,
}

impl Slide {
    pub const THERE: Slide = Slide { away: false, from: 0.0, since: None };

    /// How far down it is now, of 1. Fast at first.
    fn down(&self) -> f32 {
        let to = self.away as u32 as f32;
        let part = self.since.map_or(1.0, |since| (since.elapsed().as_secs_f32() / TIME.as_secs_f32()).min(1.0));
        self.from + (to - self.from) * (1.0 - (1.0 - part).powi(3))
    }

    pub fn is_moving(&self) -> bool {
        self.since.is_some_and(|since| since.elapsed() < TIME)
    }
}

/// A program on it, with its open windows.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Entry {
    known_as: String,
    name: String,
    sign: Sign,
    /// What starts it, if that's known.
    words: Option<Vec<String>>,
    windows: Vec<(ClientId, u32)>,
    in_front: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Spot {
    Menu,
    Entry(usize),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Dock {
    pub area: Area,
    entries: Vec<Entry>,
    /// How large signs are, and each with what's beside it.
    sign: i32,
    cell: i32,
    on: Option<Spot>,
    menu_open: bool,
    /// It isn't on its way.
    rests: bool,
}

impl Dock {
    fn place(&self, spot: Spot) -> Area {
        let first = self.area.left + PADDING.0;
        let (left, width) = match spot {
            Spot::Menu => (first, self.full_cell()),
            Spot::Entry(index) => (first + before_entries(self.full_cell()) + index as i32 * (self.cell + GAP), self.cell),
        };
        Area { left, top: self.area.top + PADDING.1, right: left + width, bottom: self.area.bottom - PADDING.1 }
    }

    fn full_cell(&self) -> i32 {
        self.area.height() - PADDING.1 * 2 - OVER - UNDER + BESIDE * 2
    }

    /// (Down to the edge of the screen, where the mouse stops by itself.)
    pub fn has(&self, x: i32, y: i32) -> bool {
        (self.area.left..self.area.right).contains(&x) && y >= self.area.top
    }

    fn spot(&self, x: i32, y: i32) -> Option<Spot> {
        let on = |spot: Spot| {
            let place = self.place(spot);
            // (No gaps: each has half of them.)
            (place.left - GAP / 2..place.right + GAP / 2).contains(&x)
        };
        let all = std::iter::once(Spot::Menu).chain((0..self.entries.len()).map(Spot::Entry));
        self.has(x, y).then(|| all.into_iter().find(|&spot| on(spot))).flatten()
    }

    /// What the pointer is on, by name.
    pub fn hint(&self, screen: i32) -> Option<Hint> {
        let spot = self.on.filter(|_| self.rests)?;
        let words = match spot {
            Spot::Menu => "Menu".to_string(),
            Spot::Entry(index) => self.entries[index].name.clone(),
        };
        let words = font::shortened(&words, NOTE, 300);
        let width = font::width(&words, NOTE) + 24;
        let place = self.place(spot);
        let left = ((place.left + place.right - width) / 2).clamp(MARGIN, (screen - MARGIN - width).max(MARGIN));
        Some(Hint { area: Area::new(left, self.area.top - 8 - 28, width, 28), words })
    }

    pub fn draw(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        let light = |to: &mut Picture, spot: Spot, chosen: bool| {
            if chosen || self.on == Some(spot) {
                look::draw_panel(to, self.place(spot), ROUND_BUTTON, if chosen { palette.soft } else { mix(palette.sunk, palette.words, 16) }, 255, clip);
            }
        };
        light(to, Spot::Menu, self.menu_open);
        let place = self.place(Spot::Menu);
        let size = place.width() - BESIDE * 2;
        let square = Area::new(place.left + BESIDE, place.top + OVER, size, size);
        look::draw_panel(to, square, size / 4, palette.accent, 255, clip);
        draw_mark(to, square.grown(-size / 4), palette.on_accent, clip);

        if !self.entries.is_empty() {
            let line = Area::new(place.right + GAP + LINE.1, place.top + 12, LINE.0, place.height() - 24);
            look::draw_panel(to, line, 0, palette.words, 50, clip);
        }
        for (index, entry) in self.entries.iter().enumerate() {
            let place = self.place(Spot::Entry(index));
            light(to, Spot::Entry(index), false);
            let (left, top) = (place.left + (place.width() - self.sign) / 2, place.top + OVER + (size - self.sign) / 2);
            entry.sign.draw(to, left, top, self.sign, clip);
            if !entry.windows.is_empty() {
                let (width, colour) = if entry.in_front { (self.sign * 2 / 3, palette.accent) } else { (self.sign / 3, palette.faint) };
                let line = Area::new(place.left + (place.width() - width) / 2, place.bottom - 6, width, 3);
                look::draw_panel(to, line, 1, colour, 255, clip);
            }
        }
    }
}

/// From the menu's button to the first program.
fn before_entries(cell: i32) -> i32 {
    cell + GAP + LINE.1 * 2 + LINE.0 + GAP
}

/// The name of what the pointer is on.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Hint {
    pub area: Area,
    words: String,
}

impl Hint {
    pub fn draw(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        font::write_in(to, self.area, &self.words, NOTE, palette.words, clip);
    }
}

/// Velora's V, in the square `area`.
fn draw_mark(to: &mut Picture, area: Area, colour: u32, clip: Area) {
    let half = area.width() as f32 / 2.0;
    for y in area.top..area.bottom {
        for x in area.left..area.right {
            if clip.has(x, y) {
                let much = look::part_of_mark(((x - area.left) as f32 + 0.5 - half) / half, ((y - area.top) as f32 + 0.5 - half) / half, half);
                to.tint(x, y, colour, (much * 255.0) as u32);
            }
        }
    }
}

impl Desktop {
    fn entries(&self) -> Vec<Entry> {
        let always = ALWAYS.iter().filter_map(|name| self.programs.iter().find(|program| program.known_as == *name));
        let mut entries: Vec<Entry> = always.map(|program| Entry {
            known_as: program.known_as.clone(),
            name: program.name.clone(),
            sign: Sign { icon: program.icon.clone(), name: program.name.clone() },
            words: Some(program.words.clone()),
            windows: Vec::new(),
            in_front: false,
        }).collect();
        let mut windows: Vec<_> = self.windows.iter().filter(|window| window.open).collect();
        windows.sort_by_key(|window| window.number);
        for window in windows {
            let known = entries.iter().position(|entry| !window.app.is_empty() && entry.known_as == window.app);
            let index = known.unwrap_or_else(|| {
                let sign = self.sign_of(window);
                let words = self.programs.iter().find(|program| program.is_known_as(&window.app)).map(|program| program.words.clone());
                entries.push(Entry { known_as: window.app.clone(), name: sign.name.clone(), sign, words, windows: Vec::new(), in_front: false });
                entries.len() - 1
            });
            let entry = &mut entries[index];
            let key = (window.client, window.surface);
            entry.windows.push(key);
            entry.in_front |= self.focus == Some(key);
        }
        // An open one goes by what its window says, or how many there are.
        for entry in &mut entries {
            match entry.windows[..] {
                [] => {}
                [key] => entry.name = self.index_of(key).map(|index| self.windows[index].title.clone()).filter(|title| !title.is_empty()).unwrap_or(std::mem::take(&mut entry.name)),
                _ => entry.name = format!("{}, {} windows", entry.name, entry.windows.len()),
            }
        }
        entries
    }

    /// As it is when it isn't moving. None if it's away.
    pub(super) fn dock_at_rest(&self) -> Option<Dock> {
        (!self.slide.away).then(|| self.whole_dock())
    }

    fn whole_dock(&self) -> Dock {
        let height = height(&self.settings);
        let full = sign_size(&self.settings) + BESIDE * 2;
        let mut entries = self.entries();
        let room = self.width - MARGIN * 2 - PADDING.0 * 2 - before_entries(full) + GAP;
        entries.truncate((room / (SMALLEST + GAP)).max(0) as usize);
        let count = entries.len() as i32;
        let cell = if count == 0 { full } else { (room / count - GAP).min(full) };
        let programs = if count == 0 { full } else { before_entries(full) + count * (cell + GAP) - GAP };
        let width = PADDING.0 * 2 + programs;
        // (Those that are small keep a little room beside them.)
        let sign = sign_size(&self.settings).min(cell - 6);
        Dock { area: Area::new((self.width - width) / 2, self.dock_top(), width, height), entries, sign, cell, on: None, menu_open: self.menu.is_some(), rests: true }
    }

    /// As it's to be seen now. None if there's nothing of it.
    pub(super) fn dock(&self) -> Option<Dock> {
        let down = self.slide.down();
        if down >= 1.0 {
            return None;
        }
        let mut dock = self.whole_dock();
        if self.grab == Grab::None && !self.slide.away && !self.is_covered(self.pointer.0, self.pointer.1) {
            dock.on = dock.spot(self.pointer.0, self.pointer.1);
        }
        // (With its shadow, it has to go further than its height.)
        let far = look::reach(Area::NONE).top.abs() + MARGIN + dock.area.height();
        dock.area = dock.area.moved(0, (far as f32 * down) as i32);
        dock.rests = down == 0.0;
        Some(dock)
    }

    /// By the menu, on a small screen.
    fn is_covered(&self, x: i32, y: i32) -> bool {
        self.seen_menu().is_some_and(|menu| menu.area.has(x, y))
    }

    /// Whether it should be away now.
    fn is_dock_unwanted(&self) -> bool {
        let filled = self.windows.iter().any(|window| window.is_visible() && window.mode != Mode::Normal);
        if !filled || self.menu.is_some() {
            return false;
        }
        if self.front().is_some_and(|index| self.windows[index].mode == Mode::Fullscreen) {
            return true;
        }
        if self.grab != Grab::None {
            return self.slide.away; // Something is being pulled, or pressed.
        }
        let (x, y) = self.pointer;
        let near = !self.slide.away && self.whole_dock().area.grown(MARGIN).has(x, y);
        !near && y < self.height - 1
    }

    /// Begin to move it, if it's to be elsewhere. True if so.
    pub(super) fn move_dock(&mut self) -> bool {
        let away = self.is_dock_unwanted();
        if away == self.slide.away {
            return false;
        }
        self.slide = Slide { away, from: self.slide.down(), since: Some(Instant::now()) };
        true
    }

    pub(super) fn press_dock(&mut self, code: u32) -> bool {
        const TWICE: Duration = Duration::from_millis(400);
        let (x, y) = self.pointer;
        let Some(dock) = self.dock_at_rest().filter(|dock| dock.has(x, y)) else { return false };
        let spot = dock.spot(x, y);
        let had_menu = self.menu.is_some();
        self.close_panels();
        match spot {
            Some(Spot::Menu) if code == LEFT_BUTTON && !had_menu => self.open_menu(),
            Some(Spot::Entry(index)) if code == LEFT_BUTTON => {
                // (Clicking twice, as on a file, isn't to undo it or start two.)
                let twice = self.clicked.is_some_and(|(when, at_x, at_y)| when.elapsed() < TWICE && (x - at_x).abs() < 5 && (y - at_y).abs() < 5);
                self.clicked = Some((Instant::now(), x, y));
                if !twice {
                    self.press_entry(&dock.entries[index]);
                }
            }
            Some(Spot::Entry(index)) if code == MIDDLE_BUTTON => self.start_entry(&dock.entries[index]),
            _ => {}
        }
        true
    }

    fn start_entry(&mut self, entry: &Entry) {
        if let Some(words) = &entry.words {
            self.wishes.push(Wish::Start(words.clone()));
        }
    }

    /// Start it, bring it to the front, or if it's there already, put it away
    /// or go on to its next window.
    fn press_entry(&mut self, entry: &Entry) {
        // From the one furthest behind.
        let mut windows: Vec<usize> = entry.windows.iter().filter_map(|&key| self.index_of(key)).collect();
        windows.sort_unstable();
        match windows[..] {
            [] => self.start_entry(entry),
            [only] if entry.in_front => self.put_away_from(only),
            [first, ..] if entry.in_front => self.bring_to_front(first),
            _ => {
                let seen = windows.iter().rev().find(|&&index| self.windows[index].is_visible());
                if let Some(&index) = seen.or(windows.last()) {
                    self.bring_to_front(index);
                }
            }
        }
    }
}
