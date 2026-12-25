//! The bar at the top of the screen, and the menu that opens from it: what's
//! on them, and what the mouse and the keys do there.
//!
//! What they show is worked out anew before each picture, in `Seen`, and drawn
//! again if it isn't as it was. So nothing else has to know what's on them.

use super::look::{self, mix};
use super::windows::Mode;
use super::{ClientId, Desktop};
use crate::picture::{Area, LETTER_HEIGHT, LETTER_WIDTH, Picture};
use crate::terminal::keys::character;

/// How high the bar is.
pub const BAR: i32 = 30;

/// What the desktop asks of who runs it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Wish {
    /// A program, and what it's told.
    Start(Vec<String>),
    Terminal,
    Leave,
    Restart,
    TurnOff,
}

/// What's at the right end.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Status {
    pub clock: String,
    /// How full it is, in hundredths, and whether it's being charged or is on
    /// the mains.
    pub battery: Option<(u32, bool)>,
}

/// The menu, while it's open.
#[derive(Default)]
pub(super) struct Menu {
    /// What was typed: only what has it in its name is shown.
    find: String,
    /// Which of those is picked, and which is the first that there's room for.
    picked: usize,
    first: usize,
    /// The picked one is to be clicked once more, to be sure.
    sure: bool,
}

/// What can be chosen in it.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Item {
    name: String,
    /// What its sign's colour goes by. None for what isn't a program.
    file: Option<String>,
    wish: Wish,
}

impl Item {
    /// What's lost by it can't be got back.
    fn is_final(&self) -> bool {
        matches!(self.wish, Wish::Leave | Wish::Restart | Wish::TurnOff)
    }
}

/// An open window, on the bar.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Entry {
    key: (ClientId, u32),
    title: String,
    file: String,
    in_front: bool,
    away: bool,
}

/// Something on the bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Spot {
    Start,
    Entry(usize),
    /// Where there's nothing to do.
    Other,
}

/// All that can be seen of both.
#[derive(Clone, PartialEq, Eq, Default)]
pub(super) struct Seen {
    bar: bool,
    entries: Vec<Entry>,
    status: Status,
    accent: u32,
    /// What the pointer is on.
    on: Option<Spot>,
    menu: Option<SeenMenu>,
}

#[derive(Clone, PartialEq, Eq)]
struct SeenMenu {
    area: Area,
    find: String,
    items: Vec<Item>,
    /// Which of these are picked, and to be clicked again.
    picked: usize,
    sure: bool,
    /// There are more, before and after these.
    more: (bool, bool),
}

const MARGIN: i32 = 6;
const START_WIDTH: i32 = 92;
const WIDEST_ENTRY: i32 = 190;
const MENU_WIDTH: i32 = 300;
const FIND: i32 = 40;
const ROW: i32 = 32;

const ESCAPE: u32 = 1;
const BACKSPACE: u32 = 14;
const TAB: u32 = 15;
const ENTER: [u32; 2] = [28, 96];
const UP: u32 = 103;
const DOWN: u32 = 108;

fn start_area() -> Area {
    Area::new(MARGIN, 3, START_WIDTH, BAR - 6)
}

fn letters(text: &str) -> i32 {
    text.chars().count() as i32 * LETTER_WIDTH
}

impl Status {
    /// How much room it takes.
    fn width(&self) -> i32 {
        let battery = self.battery.map_or(0, |(percent, _)| letters(&format!("{percent}%")) + 34 + 16);
        letters(&self.clock) + battery + MARGIN * 2
    }
}

/// Where window `index` of `count` is on the bar.
fn entry_area(screen: i32, status: &Status, index: usize, count: usize) -> Area {
    const GAP: i32 = 4;
    let left = start_area().right + 8;
    let room = (screen - status.width() - 8 - left).max(0);
    let each = (room / count.max(1) as i32 - GAP).clamp(1, WIDEST_ENTRY);
    Area::new(left + (each + GAP) * index as i32, 3, each, BAR - 6)
}

impl SeenMenu {
    fn row(&self, index: usize) -> Area {
        Area::new(self.area.left + 6, self.area.top + FIND + ROW * index as i32, self.area.width() - 12, ROW)
    }
}

impl Desktop {
    /// The part of the screen that windows have.
    pub(super) fn room(&self) -> Area {
        Area { top: BAR.min(self.height), ..self.whole() }
    }

    /// A window that has the whole screen has the bar's place too.
    fn has_bar(&self) -> bool {
        self.menu.is_some() || self.front().is_none_or(|index| self.windows[index].mode != Mode::Fullscreen)
    }

    fn entries(&self) -> Vec<Entry> {
        let mut windows: Vec<_> = self.windows.iter().filter(|window| window.open).collect();
        windows.sort_by_key(|window| window.number);
        windows.into_iter().map(|window| {
            let key = (window.client, window.surface);
            let file = if window.app.is_empty() { &window.title } else { &window.app };
            Entry { key, title: window.title.clone(), file: file.clone(), in_front: self.focus == Some(key), away: window.away }
        }).collect()
    }

    fn items(&self, find: &str) -> Vec<Item> {
        let programs = self.programs.iter().map(|program| Item {
            name: program.name.clone(),
            file: Some(program.known_as.clone()),
            wish: Wish::Start(program.words.clone()),
        });
        let rest = [("Leave the desktop", Wish::Leave), ("Restart", Wish::Restart), ("Turn off", Wish::TurnOff)];
        let rest = rest.into_iter().map(|(name, wish)| Item { name: name.to_string(), file: None, wish });
        let find = find.trim();
        programs.chain(rest).filter(|item| item.name.to_lowercase().contains(find)).collect()
    }

    /// How many of the menu's items there's room for.
    fn rows(&self) -> usize {
        ((self.height - BAR - FIND - 40) / ROW).max(1) as usize
    }

    fn seen_menu(&self) -> Option<SeenMenu> {
        let menu = self.menu.as_ref()?;
        let all = self.items(&menu.find);
        let count = all.len();
        let items: Vec<Item> = all.into_iter().skip(menu.first).take(self.rows()).collect();
        let height = FIND + ROW * items.len().max(1) as i32 + 6;
        let more = (menu.first > 0, menu.first + items.len() < count);
        let area = Area::new(MARGIN, BAR + 6, MENU_WIDTH.min(self.width - MARGIN * 2), height);
        Some(SeenMenu { area, find: menu.find.clone(), items, picked: menu.picked - menu.first, sure: menu.sure, more })
    }

    /// See what's to be shown now, and have it drawn if that's something else
    /// than before.
    pub(super) fn look_at_bar(&mut self) {
        let mut now = Seen {
            bar: self.has_bar(),
            entries: self.entries(),
            status: self.status.clone(),
            accent: self.settings.accent_colour(),
            on: None,
            menu: self.seen_menu(),
        };
        if self.grab == super::windows::Grab::None {
            now.on = self.spot(&now, self.pointer.0, self.pointer.1);
        }
        if now == self.seen {
            return;
        }
        let before = std::mem::replace(&mut self.seen, now);
        let reach = |seen: &Seen| seen.menu.as_ref().map_or(Area::NONE, |menu| look::reach(menu.area));
        let menus = [reach(&before), reach(&self.seen)];
        if before.menu != self.seen.menu || before.accent != self.seen.accent {
            menus.into_iter().for_each(|area| self.change(area));
        }
        // (Of the menu, the bar shows only whether it's open.)
        let opened = before.menu.is_some() != self.seen.menu.is_some();
        if opened || (Seen { menu: None, ..before }) != (Seen { menu: None, ..self.seen.clone() }) {
            self.change(Area { bottom: BAR, ..self.whole() });
        }
    }

    fn spot(&self, seen: &Seen, x: i32, y: i32) -> Option<Spot> {
        if !seen.bar || y >= BAR || seen.menu.as_ref().is_some_and(|menu| menu.area.has(x, y)) {
            return None;
        }
        // (Up to the edge of the screen, where the mouse stops by itself.)
        let on = |area: Area| (area.left..area.right).contains(&x);
        if x < start_area().right {
            return Some(Spot::Start);
        }
        let count = seen.entries.len();
        let entry = (0..count).find(|&index| on(entry_area(self.width, &seen.status, index, count)));
        Some(entry.map_or(Spot::Other, Spot::Entry))
    }

    /// Whether the bar or the menu is there, in front of any window.
    pub(super) fn is_on_bar(&self, x: i32, y: i32) -> bool {
        self.has_bar() && y < BAR || self.seen_menu().is_some_and(|menu| menu.area.has(x, y))
    }

    // --------------------------------------------------------------
    // What's done there.
    // --------------------------------------------------------------

    pub(super) fn toggle_menu(&mut self) {
        self.menu = if self.menu.is_some() { None } else { Some(Menu::default()) };
        self.look_under_pointer();
    }

    pub(super) fn close_menu(&mut self) {
        if self.menu.take().is_some() {
            self.look_under_pointer();
        }
    }

    /// The pointer moved, on the menu perhaps.
    pub(super) fn point_at_menu(&mut self) {
        let (x, y) = self.pointer;
        let Some(seen) = self.seen_menu() else { return };
        if let Some(index) = (0..seen.items.len()).find(|&index| seen.row(index).has(x, y))
            && let Some(menu) = &mut self.menu
        {
            menu.pick(menu.first + index);
        }
    }

    /// A button goes down on the bar or the menu. False if it was elsewhere.
    pub(super) fn press_bar(&mut self, first: bool) -> bool {
        let (x, y) = self.pointer;
        if let Some(seen) = self.seen_menu()
            && seen.area.has(x, y)
        {
            if first && (0..seen.items.len()).any(|index| seen.row(index).has(x, y)) {
                self.point_at_menu();
                self.choose();
            }
            return true;
        }
        self.look_at_bar();
        let Some(spot) = self.spot(&self.seen, x, y) else {
            self.close_menu();
            return false;
        };
        match spot {
            _ if !first => {}
            Spot::Start => self.toggle_menu(),
            Spot::Entry(index) => {
                let entry = self.seen.entries[index].clone();
                self.close_menu();
                if let Some(index) = self.index_of(entry.key) {
                    if entry.in_front { self.put_away_from(index) } else { self.bring_to_front(index) }
                }
            }
            Spot::Other => self.close_menu(),
        }
        true
    }

    /// Up is more than 0. False if the menu isn't there.
    pub(super) fn wheel_menu(&mut self, steps: i32) -> bool {
        let (x, y) = self.pointer;
        if !self.seen_menu().is_some_and(|menu| menu.area.has(x, y)) {
            return false;
        }
        self.pick_by(-steps);
        true
    }

    fn pick_by(&mut self, steps: i32) {
        let rows = self.rows();
        let Some(menu) = &self.menu else { return };
        let count = self.items(&menu.find).len();
        let Some(menu) = &mut self.menu else { return };
        menu.pick(menu.picked.saturating_add_signed(steps as isize).min(count.saturating_sub(1)));
        menu.first = menu.first.clamp((menu.picked + 1).saturating_sub(rows), menu.picked);
    }

    /// Do what's picked.
    fn choose(&mut self) {
        let Some(menu) = &self.menu else { return };
        let (picked, sure) = (menu.picked, menu.sure);
        let Some(item) = self.items(&menu.find).into_iter().nth(picked) else { return };
        if item.is_final() && !sure {
            if let Some(menu) = &mut self.menu {
                menu.sure = true;
            }
            return;
        }
        self.wishes.push(item.wish);
        self.close_menu();
    }

    /// A key goes down while the menu is open: nobody else gets it.
    pub(super) fn key_for_menu(&mut self, code: u32) {
        let Some(menu) = &mut self.menu else { return };
        match code {
            ESCAPE if menu.find.is_empty() => self.close_menu(),
            ESCAPE => *menu = Menu::default(),
            UP => self.pick_by(-1),
            DOWN | TAB => self.pick_by(1),
            BACKSPACE => {
                let find = menu.find.chars().take(menu.find.chars().count().saturating_sub(1)).collect();
                *menu = Menu { find, ..Menu::default() };
            }
            code if ENTER.contains(&code) => self.choose(),
            code => {
                const MOST: usize = 30;
                if let Some(letter) = character(code, 0)
                    && menu.find.len() < MOST
                {
                    let find = std::mem::take(&mut menu.find) + &letter.to_string();
                    *menu = Menu { find, ..Menu::default() };
                }
            }
        }
    }

    pub(super) fn draw_bar(&mut self, clip: Area) {
        self.seen.draw(&mut self.shown, clip);
    }
}

impl Menu {
    fn pick(&mut self, index: usize) {
        self.sure &= index == self.picked;
        self.picked = index;
    }
}

// ------------------------------------------------------------------
// How it looks.
// ------------------------------------------------------------------

const GROUND: u32 = 0x17171C;
const LIGHT: u32 = 0xFFFFFF;
const WORDS: u32 = 0xE6E6EA;
const WORDS_FAINT: u32 = 0x9A9AA6;
const RED: u32 = 0xFF5F57;
const GREEN: u32 = 0x4ADE80;

/// The programs' signs, by their names.
const SIGN_COLOURS: [u32; 8] = [0x3B82C4, 0x2F9E8F, 0x7C5CC4, 0xC2577E, 0xC27A35, 0x4F8F46, 0x5C6BC0, 0xA8504A];

/// A square with the first letter.
fn draw_sign(to: &mut Picture, x: i32, y: i32, file: &str, name: &str, faint: bool, clip: Area) {
    const SIZE: i32 = 18;
    let number = file.bytes().fold(5381u32, |sum, byte| sum.wrapping_mul(33) ^ byte as u32);
    let colour = SIGN_COLOURS[number as usize % SIGN_COLOURS.len()];
    look::draw_panel(to, Area::new(x, y, SIZE, SIZE), 5, colour, if faint { 110 } else { 255 }, clip);
    let letter: String = name.chars().next().into_iter().flat_map(char::to_uppercase).take(1).collect();
    to.text_within(x + (SIZE - LETTER_WIDTH) / 2 + 1, y + 1, &letter, if faint { WORDS_FAINT } else { LIGHT }, clip);
}

/// Velora's V, 12 pixels wide and 11 high.
fn draw_mark(to: &mut Picture, x: i32, y: i32, colour: u32, clip: Area) {
    const HEIGHT: i32 = 11;
    for row in 0..HEIGHT {
        for column in 0..12 {
            if clip.has(x + column, y + row) {
                let much = look::part_of_mark((column as f32 - 5.5) / 6.0, (row as f32 + 0.5) / HEIGHT as f32 * 2.0 - 1.0, 6.0);
                to.tint(x + column, y + row, mix(colour, LIGHT, 90 - 8 * row as u32), (much * 255.0) as u32);
            }
        }
    }
}

fn draw_battery(to: &mut Picture, x: i32, y: i32, percent: u32, charging: bool, clip: Area) {
    let body = Area::new(x, y, 24, 12);
    look::draw_panel(to, body, 3, WORDS_FAINT, 255, clip);
    look::draw_panel(to, body.grown(-1), 2, GROUND, 255, clip);
    look::draw_panel(to, Area::new(body.right + 1, y + 4, 2, 4), 0, WORDS_FAINT, 255, clip);
    let inside = body.grown(-2);
    let full = (inside.width() * percent.min(100) as i32 + 99) / 100;
    let colour = if charging { GREEN } else if percent <= 15 { RED } else { WORDS };
    look::draw_panel(to, Area { right: inside.left + full, ..inside }, 1, colour, 255, clip);
}

impl Seen {
    fn draw(&self, to: &mut Picture, clip: Area) {
        if self.bar {
            let whole = Area { bottom: BAR, ..to.whole() };
            self.draw_bar(to, clip.within(whole));
        }
        if let Some(menu) = &self.menu {
            menu.draw(to, self.accent, clip.within(to.whole()));
        }
    }

    fn draw_bar(&self, to: &mut Picture, clip: Area) {
        if clip.is_empty() {
            return;
        }
        let screen = to.width as i32;
        look::draw_panel(to, Area::new(0, 0, screen, BAR), 0, GROUND, 225, clip);
        look::draw_panel(to, Area::new(0, BAR - 1, screen, 1), 0, LIGHT, 18, clip);
        let line = (BAR - LETTER_HEIGHT) / 2;

        let start = start_area();
        if self.menu.is_some() || self.on == Some(Spot::Start) {
            look::draw_panel(to, start, 7, LIGHT, if self.menu.is_some() { 38 } else { 22 }, clip);
        }
        draw_mark(to, start.left + 10, line + 3, self.accent, clip);
        to.text_within(start.left + 30, line, "Velora", WORDS, clip);

        for (index, entry) in self.entries.iter().enumerate() {
            let area = entry_area(screen, &self.status, index, self.entries.len());
            let light = if entry.in_front { 34 } else { 10 } + if self.on == Some(Spot::Entry(index)) { 14 } else { 0 };
            look::draw_panel(to, area, 7, LIGHT, light, clip);
            let clip = clip.within(area);
            if area.width() >= 26 {
                draw_sign(to, area.left + 4, area.top + 3, &entry.file, &entry.file, entry.away, clip);
            }
            let title = look::shortened(&entry.title, (area.width() - 28 - 8) / LETTER_WIDTH);
            let colour = if entry.away { WORDS_FAINT } else { WORDS };
            to.text_within(area.left + 28, line, &title, colour, clip);
            if entry.in_front {
                look::draw_panel(to, Area { left: area.left + 8, top: area.bottom - 2, right: area.right - 8, bottom: area.bottom }, 1, self.accent, 255, clip);
            }
        }

        let clock = &self.status.clock;
        let left = screen - MARGIN * 2 - letters(clock);
        to.text_within(left, line, clock, WORDS, clip);
        if let Some((percent, charging)) = self.status.battery {
            let words = format!("{percent}%");
            let left = left - 16 - letters(&words);
            to.text_within(left, line, &words, WORDS, clip);
            draw_battery(to, left - 34, (BAR - 12) / 2, percent, charging, clip);
        }
    }
}

impl SeenMenu {
    fn draw(&self, to: &mut Picture, accent: u32, clip: Area) {
        let area = self.area;
        if look::reach(area).within(clip).is_empty() {
            return;
        }
        look::draw_shadow(to, area, true, clip);
        look::draw_panel(to, area, 12, mix(GROUND, LIGHT, 40), 255, clip);
        look::draw_panel(to, area.grown(-1), 11, GROUND, 255, clip);
        let clip = clip.within(area);
        let find = Area::new(area.left + 8, area.top + 7, area.width() - 16, 26);
        look::draw_panel(to, find, 7, LIGHT, 16, clip);
        let (words, colour) = if self.find.is_empty() { ("Type to search", WORDS_FAINT) } else { (self.find.as_str(), WORDS) };
        let written = to.text_within(find.left + 10, find.top + 5, words, colour, clip);
        let cursor = if self.find.is_empty() { find.left + 7 } else { written.right + 1 };
        look::draw_panel(to, Area::new(cursor, find.top + 5, 2, 16), 0, accent, 255, clip);
        if self.items.is_empty() {
            to.text_within(area.left + 16, area.top + FIND + 8, "Nothing by that name", WORDS_FAINT, clip);
        }
        for (index, item) in self.items.iter().enumerate() {
            let row = self.row(index);
            let picked = index == self.picked;
            // A line before what isn't a program.
            if item.file.is_none() && index > 0 && self.items[index - 1].file.is_some() {
                look::draw_panel(to, Area::new(row.left + 6, row.top, row.width() - 12, 1), 0, LIGHT, 30, clip);
            }
            let sure = picked && self.sure;
            if picked {
                let (colour, much) = if sure { (RED, 150) } else { (accent, 70) };
                look::draw_panel(to, Area { top: row.top + 1, bottom: row.bottom - 1, ..row }, 7, colour, much, clip);
            }
            if let Some(file) = &item.file {
                draw_sign(to, row.left + 8, row.top + 7, file, &item.name, false, clip);
            }
            let words = if sure { format!("{}? Once more to do it", item.name) } else { item.name.clone() };
            let words = look::shortened(&words, (row.width() - 42) / LETTER_WIDTH);
            to.text_within(row.left + 36, row.top + 8, &words, WORDS, clip);
        }
        // There's more than fits.
        for (more, top) in [(self.more.0, area.top + FIND - 6), (self.more.1, area.bottom - 5)] {
            if more {
                look::draw_panel(to, Area::new(area.left + area.width() / 2 - 12, top, 24, 3), 1, WORDS_FAINT, 255, clip);
            }
        }
    }
}
