//! The bar at the top of the screen, and the menu that opens from it: what's
//! on them, and what the mouse and the keys do there.
//!
//! What they show is worked out anew before each picture, in `Seen`, and drawn
//! again if it isn't as it was. So nothing else has to know what's on them.

use std::time::{Duration, Instant};

use super::look;
use super::windows::{Grab, Mode, Window};
use super::{ClientId, Desktop};
use crate::field::{Did, Field};
use crate::font::{self, BODY, NOTE, TITLE};
use crate::icon::{self, Sign};
use crate::parts::{self, State};
use crate::picture::{Area, Picture};
use crate::settings::Settings;
use crate::style::{Palette, ROUND_BUTTON, ROUND_PANEL, ROUND_SMALL};
use crate::terminal::keys::{CONTROL, SHIFT};

/// How high the bar is.
pub const BAR: i32 = 32;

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
pub(super) struct Menu {
    /// What was typed: only what has it in its name is shown.
    find: Field,
    /// Which of those is picked, and in which row the programs that there's
    /// room for begin.
    picked: usize,
    first: usize,
    /// The picked one is to be clicked once more, to be sure.
    sure: bool,
}

/// What can be chosen in it.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Item {
    name: String,
    /// None for what isn't a program.
    sign: Option<Sign>,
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
    sign: Sign,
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
    settings: Settings,
    /// What the pointer is on.
    on: Option<Spot>,
    menu: Option<SeenMenu>,
}

#[derive(Clone, PartialEq, Eq)]
struct SeenMenu {
    area: Area,
    find: Field,
    /// The programs that there's room for, in rows of so many, and how many
    /// come before them. Then what's at the bottom.
    programs: Vec<Item>,
    columns: usize,
    before: usize,
    rest: Vec<Item>,
    /// Which one is picked, counted through all of them, and is to be clicked
    /// again.
    picked: usize,
    sure: bool,
    /// How many programs there are in all.
    count: usize,
}

const MARGIN: i32 = 8;
const START_WIDTH: i32 = 32;
const WIDEST_ENTRY: i32 = 190;
const GAP: i32 = 4;
/// On both: from the top of the bar, and how high.
const INSIDE: (i32, i32) = (4, BAR - 8);

/// The menu: a field to type in, a square for each program, and a line of
/// words.
const PADDING: i32 = 12;
const FIND: i32 = 36;
const CELL: (i32, i32) = (97, 88);
const COLUMNS: usize = 4;
const BIG_SIGN: i32 = 44;
const FOOT: i32 = 32;

const ESCAPE: u32 = 1;
const TAB: u32 = 15;
const ENTER: [u32; 2] = [28, 96];
const UP: u32 = 103;
const DOWN: u32 = 108;
const BACK: u32 = 105;
const ON: u32 = 106;

fn start_area() -> Area {
    Area::new(MARGIN, INSIDE.0, START_WIDTH, INSIDE.1)
}

/// The battery's picture, and the bolt beside it.
const BATTERY: (i32, i32) = (22, 12);
const BOLT: i32 = 12;

impl Status {
    /// How much room the battery takes, with what's between it and the clock.
    fn battery_width(&self) -> i32 {
        self.battery.map_or(0, |(percent, on)| if on { BOLT + 2 } else { 0 } + BATTERY.0 + 8 + font::width(&format!("{percent}%"), BODY) + 16)
    }

    fn width(&self) -> i32 {
        font::width(&self.clock, BODY) + self.battery_width() + MARGIN * 2
    }
}

/// Where the windows are on the bar: each as wide as its title needs, if
/// there's room for that.
fn entry_areas(screen: i32, status: &Status, entries: &[Entry]) -> Vec<Area> {
    let mut left = start_area().right + 8;
    let room = (screen - status.width() - 8 - left).max(0);
    let count = entries.len().max(1) as i32;
    let mut widths: Vec<i32> = entries.iter().map(|entry| (28 + 10 + font::width(&entry.title, TITLE)).min(WIDEST_ENTRY)).collect();
    if widths.iter().map(|width| width + GAP).sum::<i32>() > room {
        widths.fill((room / count - GAP).clamp(1, WIDEST_ENTRY));
    }
    widths.into_iter().map(|width| {
        left += width + GAP;
        Area::new(left - width - GAP, INSIDE.0, width, INSIDE.1)
    }).collect()
}

/// The field in a menu, and where its text is.
fn find_areas(menu: Area) -> (Area, Area) {
    let field = Area::new(menu.left + PADDING, menu.top + PADDING, menu.width() - PADDING * 2, FIND);
    (field, Area { left: field.left + 36, right: field.right - 10, ..field })
}

impl SeenMenu {
    fn rows(&self) -> i32 {
        self.programs.len().div_ceil(self.columns) as i32
    }

    /// Where the line at the bottom is.
    fn foot(&self) -> Area {
        Area { left: self.area.left + PADDING, right: self.area.right - PADDING, top: self.area.bottom - 8 - FOOT, bottom: self.area.bottom - 8 }
    }

    /// Everything that can be clicked, and its number.
    fn places(&self) -> Vec<(usize, &Item, Area)> {
        let grid = (self.area.left + (self.area.width() - CELL.0 * self.columns as i32) / 2, self.area.top + PADDING + FIND + 8);
        let programs = self.programs.iter().enumerate().map(|(index, item)| {
            let (row, column) = ((index / self.columns) as i32, (index % self.columns) as i32);
            (self.before + index, item, Area::new(grid.0 + column * CELL.0, grid.1 + row * CELL.1, CELL.0, CELL.1))
        });
        let foot = self.foot();
        let mut left = foot.left;
        let rest = self.rest.iter().enumerate().filter_map(move |(index, item)| {
            let number = self.count + index;
            if self.sure {
                // The question has all of the line.
                return (number == self.picked).then_some((number, item, foot));
            }
            let width = font::width(&item.name, BODY) + 16;
            left += width + GAP;
            Some((number, item, Area { left: left - width - GAP, right: left - GAP, ..foot }))
        });
        programs.chain(rest).collect()
    }

    fn at(&self, x: i32, y: i32) -> Option<usize> {
        self.places().into_iter().find(|(.., area)| area.has(x, y)).map(|(number, ..)| number)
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
            Entry { key, title: window.title.clone(), sign: self.sign_of(window), in_front: self.focus == Some(key), away: window.away }
        }).collect()
    }

    /// By the program that it belongs to, if the menu has that.
    pub(super) fn sign_of(&self, window: &Window) -> Sign {
        let known = self.programs.iter().find(|program| program.known_as == window.app);
        let name = if window.app.is_empty() { &window.title } else { &window.app };
        known.map_or_else(|| Sign { icon: String::new(), name: name.clone() }, |program| Sign { icon: program.icon.clone(), name: program.name.clone() })
    }

    fn items(&self, find: &str) -> Vec<Item> {
        let programs = self.programs.iter().map(|program| Item {
            name: program.name.clone(),
            sign: Some(Sign { icon: program.icon.clone(), name: program.name.clone() }),
            wish: Wish::Start(program.words.clone()),
        });
        let rest = [("Leave the desktop", Wish::Leave), ("Restart", Wish::Restart), ("Turn off", Wish::TurnOff)];
        let rest = rest.into_iter().map(|(name, wish)| Item { name: name.to_string(), sign: None, wish });
        let find = find.trim().to_lowercase();
        programs.chain(rest).filter(|item| item.name.to_lowercase().contains(&find)).collect()
    }

    /// How many programs the menu has in a row, and how many rows there's
    /// room for.
    fn grid(&self) -> (usize, usize) {
        let columns = ((self.width - (MARGIN + PADDING) * 2) / CELL.0).clamp(1, COLUMNS as i32) as usize;
        let rows = ((self.height - BAR - 8 - PADDING - FIND - 8 - 8 - FOOT - 8 - 8) / CELL.1).max(1) as usize;
        (columns, rows)
    }

    fn menu_width(&self) -> i32 {
        CELL.0 * self.grid().0 as i32 + PADDING * 2
    }

    fn new_menu(&self) -> Menu {
        let room = find_areas(Area::new(0, 0, self.menu_width(), 0)).1.width();
        Menu { find: Field::new(room), picked: 0, first: 0, sure: false }
    }

    fn seen_menu(&self) -> Option<SeenMenu> {
        let menu = self.menu.as_ref()?;
        let (columns, rows) = self.grid();
        let (programs, rest): (Vec<Item>, Vec<Item>) = self.items(menu.find.text()).into_iter().partition(|item| item.sign.is_some());
        let (count, before) = (programs.len(), menu.first * columns);
        let programs: Vec<Item> = programs.into_iter().skip(before).take(rows * columns).collect();
        let mut seen = SeenMenu { area: Area::NONE, find: menu.find.clone(), programs, columns, before, rest, picked: menu.picked, sure: menu.sure, count };
        // (With nothing found there's a line that says so.)
        let grid = if count + seen.rest.len() == 0 { FOOT } else { seen.rows() * CELL.1 };
        let foot = if seen.rest.is_empty() { 0 } else { 8 + FOOT };
        seen.area = Area::new(MARGIN, BAR + 8, self.menu_width(), PADDING + FIND + 8 + grid + foot + 8);
        Some(seen)
    }

    /// See what's to be shown now, and have it drawn if that's something else
    /// than before.
    pub(super) fn look_at_bar(&mut self) {
        let mut now = Seen {
            bar: self.has_bar(),
            entries: self.entries(),
            status: self.status.clone(),
            settings: self.settings,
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
        if before.menu != self.seen.menu || before.settings != self.seen.settings {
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
        let entry = entry_areas(self.width, &seen.status, &seen.entries).into_iter().position(on);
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
        self.menu = if self.menu.is_some() { None } else { Some(self.new_menu()) };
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
        if let (Some(index), Some(menu)) = (seen.at(x, y), &mut self.menu) {
            menu.pick(index);
        }
    }

    /// A button goes down on the bar or the menu. False if it was elsewhere.
    pub(super) fn press_bar(&mut self, first: bool) -> bool {
        let (x, y) = self.pointer;
        if let Some(seen) = self.seen_menu()
            && seen.area.has(x, y)
        {
            if first && find_areas(seen.area).0.has(x, y) {
                self.grab = Grab::Find;
                self.press_find(false);
            }
            if first && seen.at(x, y).is_some() {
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

    /// The button goes down on the menu's field, or is down and `pulled`.
    pub(super) fn press_find(&mut self, pulled: bool) {
        const TWICE: Duration = Duration::from_millis(400);
        let Some(seen) = self.seen_menu() else { return };
        let (x, y) = self.pointer;
        let twice = !pulled && self.clicked.is_some_and(|(when, at, _)| when.elapsed() < TWICE && (x - at).abs() < 5);
        if !pulled {
            self.clicked = (!twice).then(|| (Instant::now(), x, y));
        }
        let Some(menu) = &mut self.menu else { return };
        if twice {
            self.grab = Grab::Nothing;
            menu.find.choose_all();
        } else {
            menu.find.press(x - find_areas(seen.area).1.left, pulled);
        }
    }

    /// Up is more than 0. False if the menu isn't there.
    pub(super) fn wheel_menu(&mut self, steps: i32) -> bool {
        let (x, y) = self.pointer;
        if !self.seen_menu().is_some_and(|menu| menu.area.has(x, y)) {
            return false;
        }
        // (A row at a time. What's picked stays among what's seen.)
        let (columns, rows) = self.grid();
        let programs = self.seen_menu().map_or(0, |menu| menu.count);
        let Some(menu) = &mut self.menu else { return true };
        let most = programs.div_ceil(columns).saturating_sub(rows);
        menu.first = menu.first.saturating_add_signed(-steps as isize).min(most);
        self.point_at_menu();
        true
    }

    /// Go from what's picked to another: by one, or by a row of programs.
    fn pick_by(&mut self, steps: isize, by_row: bool) {
        let (columns, rows) = self.grid();
        let Some(seen) = self.seen_menu() else { return };
        let Some(menu) = &mut self.menu else { return };
        let (programs, last) = (seen.count, (seen.count + seen.rest.len()).saturating_sub(1));
        let to = match menu.picked {
            picked if !by_row => picked.saturating_add_signed(steps).min(last),
            // From the line at the bottom to the last row, and back.
            picked if picked >= programs => if steps < 0 { programs.saturating_sub(1) } else { picked },
            picked if steps > 0 && picked / columns == programs.saturating_sub(1) / columns => programs.min(last),
            picked if steps > 0 => (picked + columns).min(programs - 1),
            picked => picked.checked_sub(columns).unwrap_or(picked),
        };
        menu.pick(to);
        if to < programs {
            let row = to / columns;
            menu.first = menu.first.clamp((row + 1).saturating_sub(rows), row);
        }
    }

    /// Do what's picked.
    fn choose(&mut self) {
        let Some(menu) = &self.menu else { return };
        let (picked, sure) = (menu.picked, menu.sure);
        let Some(item) = self.items(menu.find.text()).into_iter().nth(picked) else { return };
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
        let (down, locked) = self.modifiers();
        let held = down | locked;
        let Some(menu) = &mut self.menu else { return };
        // (Without Shift or Control, the arrows are for the programs.)
        let plain = held & (SHIFT | CONTROL) == 0;
        match code {
            ESCAPE if menu.find.text().is_empty() => return self.close_menu(),
            ESCAPE => self.menu = Some(self.new_menu()),
            UP => self.pick_by(-1, true),
            DOWN => self.pick_by(1, true),
            BACK if plain => self.pick_by(-1, false),
            ON if plain => self.pick_by(1, false),
            TAB => self.pick_by(1, false),
            code if ENTER.contains(&code) => self.choose(),
            code => {
                let did = menu.find.key(code, held);
                let changed = matches!(did, Did::Changed | Did::Cut(_) | Did::Paste);
                match did {
                    Did::Copy(text) | Did::Cut(text) => self.copy_text(text),
                    Did::Paste => {
                        let text = self.copied_text().unwrap_or_default();
                        if let Some(menu) = &mut self.menu
                            && !text.is_empty()
                        {
                            menu.find.insert(&text);
                        }
                    }
                    Did::Nothing | Did::Moved | Did::Changed => {}
                }
                if let Some(menu) = &mut self.menu
                    && changed
                {
                    (menu.picked, menu.first, menu.sure) = (0, 0, false);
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

fn draw_battery(to: &mut Picture, x: i32, y: i32, percent: u32, palette: &Palette, clip: Area) {
    let body = Area::new(x, y, BATTERY.0 - 3, BATTERY.1);
    look::draw_panel(to, body, 3, palette.words, 255, clip);
    look::draw_panel(to, body.grown(-1), 2, palette.ground, 255, clip);
    look::draw_panel(to, Area::new(body.right + 1, y + 4, 2, 4), 0, palette.words, 255, clip);
    let inside = body.grown(-2);
    let full = (inside.width() * percent.min(100) as i32 + 99) / 100;
    let colour = if percent <= 15 { palette.danger } else { palette.words };
    look::draw_panel(to, Area { right: inside.left + full, ..inside }, 1, colour, 255, clip);
}

impl Seen {
    fn draw(&self, to: &mut Picture, clip: Area) {
        let palette = Palette::of(&self.settings);
        if self.bar {
            let whole = Area { bottom: BAR, ..to.whole() };
            self.draw_bar(to, &palette, clip.within(whole));
        }
        if let Some(menu) = &self.menu {
            menu.draw(to, &palette, clip.within(to.whole()));
        }
    }

    fn draw_bar(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        if clip.is_empty() {
            return;
        }
        let screen = to.width as i32;
        look::draw_panel(to, Area::new(0, 0, screen, BAR), 0, palette.ground, 255, clip);
        look::draw_panel(to, Area::new(0, BAR - 1, screen, 1), 0, palette.line.0, palette.line.1, clip);
        let line = (BAR - BODY.line) / 2;

        let start = start_area();
        if self.menu.is_some() || self.on == Some(Spot::Start) {
            look::draw_panel(to, start, ROUND_SMALL, if self.menu.is_some() { palette.soft } else { palette.sunk }, 255, clip);
        }
        draw_mark(to, Area::new(start.left + 9, start.top + 5, 14, 14), palette.accent, clip);

        for (index, (entry, area)) in self.entries.iter().zip(entry_areas(screen, &self.status, &self.entries)).enumerate() {
            if entry.in_front || self.on == Some(Spot::Entry(index)) {
                look::draw_panel(to, area, ROUND_SMALL, palette.sunk, 255, clip);
            }
            let clip = clip.within(area);
            if area.width() >= 24 {
                entry.sign.draw(to, area.left + 4, area.top + 3, 18, clip);
            }
            let (style, colour) = if entry.in_front { (TITLE, palette.words) } else if entry.away { (BODY, palette.faint) } else { (BODY, palette.words) };
            let title = font::shortened(&entry.title, style, area.width() - 28 - 8);
            font::write(to, area.left + 28, line, &title, style, colour, clip);
            if entry.in_front {
                look::draw_panel(to, Area { left: area.left + 6, top: area.bottom - 2, right: area.right - 6, bottom: area.bottom }, 1, palette.accent, 255, clip);
            }
        }

        let clock = &self.status.clock;
        let left = screen - MARGIN * 2 - font::width(clock, BODY);
        font::write(to, left, line, clock, BODY, palette.words, clip);
        if let Some((percent, on)) = self.status.battery {
            let mut left = left - self.status.battery_width();
            if on {
                icon::draw(to, Area::new(left, (BAR - BOLT) / 2, BOLT, BOLT), &icon::BOLT, palette.accent, clip);
                left += BOLT + 2;
            }
            draw_battery(to, left, (BAR - BATTERY.1) / 2, percent, palette, clip);
            font::write(to, left + BATTERY.0 + 8, line, &format!("{percent}%"), BODY, palette.words, clip);
        }
    }
}

impl SeenMenu {
    fn draw(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        let area = self.area;
        if look::reach(area).within(clip).is_empty() {
            return;
        }
        look::draw_shadow(to, area, look::FRONT, clip);
        look::draw_panel(to, area, ROUND_PANEL, palette.ground, 255, clip);
        let clip = clip.within(area);
        let (find, words) = find_areas(area);
        look::draw_panel(to, find, ROUND_BUTTON, palette.sunk, 255, clip);
        icon::draw(to, Area::new(find.left + 12, find.top + 10, 16, 16), &icon::SEARCH, palette.faint, clip);
        self.find.draw(to, words, "Type to search", palette, clip);
        if self.count + self.rest.len() == 0 {
            font::write(to, find.left + 12, find.bottom + 14, "Nothing by that name", BODY, palette.faint, clip);
        }
        if !self.rest.is_empty() && !self.programs.is_empty() {
            look::draw_panel(to, Area { top: self.foot().top - 4, bottom: self.foot().top - 3, ..self.foot() }, 0, palette.line.0, palette.line.1, clip);
        }
        for (number, item, place) in self.places() {
            let picked = number == self.picked;
            if let Some(sign) = &item.sign {
                if picked {
                    look::draw_panel(to, place, ROUND_BUTTON, palette.soft, 255, clip);
                }
                sign.draw(to, place.left + (place.width() - BIG_SIGN) / 2, place.top + 10, BIG_SIGN, clip);
                let name = font::shortened(&item.name, NOTE, place.width() - 6);
                font::write_in(to, Area { top: place.top + 60, bottom: place.top + 60 + NOTE.line, ..place }, &name, NOTE, palette.words, clip);
            } else if picked && self.sure {
                let sure = Palette { accent: palette.danger, on_accent: palette.ground, ..*palette };
                parts::button(to, place, &format!("{}? Once more to do it", item.name), State { chosen: true, ..State::default() }, &sure, clip);
            } else {
                if picked {
                    look::draw_panel(to, place, ROUND_SMALL, palette.soft, 255, clip);
                }
                font::write_in(to, place, &item.name, BODY, if picked { palette.words } else { palette.faint }, clip);
            }
        }
        // There are more than fit: how far down this is.
        if self.programs.len() < self.count {
            let all = Area::new(area.right - 7, find.bottom + 8, 3, self.rows() * CELL.1);
            let at = |number: usize| all.top + all.height() * number as i32 / self.count as i32;
            look::draw_panel(to, Area { top: at(self.before), bottom: at(self.before + self.programs.len()), ..all }, 1, palette.faint, 255, clip);
        }
    }
}
