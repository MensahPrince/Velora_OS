//! The menu, over the dock: a field to type in, and the programs.

use std::time::{Duration, Instant};

use super::Desktop;
use super::look;
use super::panels::{Item, MARGIN, ONCE_MORE, Wish};
use super::windows::{Grab, LEFT_BUTTON, Window};
use crate::field::{Did, Field};
use crate::font::{self, BODY, NOTE};
use crate::icon::{self, Sign};
use crate::picture::{Area, Picture};
use crate::style::{Palette, ROUND_BUTTON};
use crate::terminal::keys::{CONTROL, SHIFT};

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

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SeenMenu {
    pub area: Area,
    find: Field,
    /// Those that there's room for, in rows of so many, and how many come
    /// before them.
    items: Vec<Item>,
    columns: usize,
    before: usize,
    /// Which one is picked, counted through all of them, and is to be clicked
    /// again.
    picked: usize,
    sure: bool,
    /// How many there are in all.
    count: usize,
}

const PADDING: i32 = 12;
const FIND: i32 = 36;
const CELL: (i32, i32) = (97, 88);
const COLUMNS: usize = 4;
const BIG_SIGN: i32 = 44;

const ESCAPE: u32 = 1;
const TAB: u32 = 15;
const ENTER: [u32; 2] = [28, 96];
const UP: u32 = 103;
const DOWN: u32 = 108;
const BACK: u32 = 105;
const ON: u32 = 106;

/// The field in a menu, and where its text is.
fn find_areas(menu: Area) -> (Area, Area) {
    let field = Area::new(menu.left + PADDING, menu.top + PADDING, menu.width() - PADDING * 2, FIND);
    (field, Area { left: field.left + 36, right: field.right - 10, ..field })
}

impl SeenMenu {
    /// Everything that can be clicked, and its number.
    fn places(&self) -> impl Iterator<Item = (usize, &Item, Area)> {
        let grid = (self.area.left + (self.area.width() - CELL.0 * self.columns as i32) / 2, self.area.top + PADDING + FIND + 8);
        self.items.iter().enumerate().map(move |(index, item)| {
            let (row, column) = ((index / self.columns) as i32, (index % self.columns) as i32);
            (self.before + index, item, Area::new(grid.0 + column * CELL.0, grid.1 + row * CELL.1, CELL.0, CELL.1))
        })
    }

    fn at(&self, x: i32, y: i32) -> Option<usize> {
        self.places().find(|(.., area)| area.has(x, y)).map(|(number, ..)| number)
    }
}

impl Desktop {
    /// By the program that it belongs to, if the menu has that.
    pub(super) fn sign_of(&self, window: &Window) -> Sign {
        let known = self.programs.iter().find(|program| program.is_known_as(&window.app));
        let name = if window.app.is_empty() { &window.title } else { &window.app };
        known.map_or_else(|| Sign { icon: String::new(), name: name.clone() }, |program| Sign { icon: program.icon.clone(), name: program.name.clone() })
    }

    /// All programs, or those with `find` in their name. Turning off has a
    /// button of its own, and is here only for who types it.
    fn items(&self, find: &str) -> Vec<Item> {
        let programs = self.programs.iter().map(|program| Item {
            name: program.name.clone(),
            sign: Sign { icon: program.icon.clone(), name: program.name.clone() },
            wish: Wish::Start(program.words.clone()),
        });
        let find = find.trim().to_lowercase();
        let finals = Item::finals().filter(|_| !find.is_empty());
        programs.chain(finals).filter(|item| item.name.to_lowercase().contains(&find)).collect()
    }

    /// How many the menu has in a row, and how many rows there's room for.
    fn grid(&self) -> (usize, usize) {
        let columns = ((self.width - (MARGIN + PADDING) * 2) / CELL.0).clamp(1, COLUMNS as i32) as usize;
        let room = self.dock_top() - MARGIN - self.room().top;
        let rows = ((room - PADDING - FIND - 8 - 8) / CELL.1).max(1) as usize;
        (columns, rows)
    }

    fn menu_width(&self) -> i32 {
        CELL.0 * self.grid().0 as i32 + PADDING * 2
    }

    fn new_menu(&self) -> Menu {
        let room = find_areas(Area::new(0, 0, self.menu_width(), 0)).1.width();
        Menu { find: Field::new(room), picked: 0, first: 0, sure: false }
    }

    pub(super) fn seen_menu(&self) -> Option<SeenMenu> {
        let menu = self.menu.as_ref()?;
        let (columns, rows) = self.grid();
        let items = self.items(menu.find.text());
        let (count, before) = (items.len(), menu.first * columns);
        let items: Vec<Item> = items.into_iter().skip(before).take(rows * columns).collect();
        // It stays as high as it is with all of them, so that the field doesn't
        // move while one types.
        let most = count.max(self.programs.len()).max(1);
        let height = PADDING + FIND + 8 + most.div_ceil(columns).min(rows) as i32 * CELL.1 + 8;
        let area = Area::new((self.width - self.menu_width()) / 2, self.dock_top() - MARGIN - height, self.menu_width(), height);
        Some(SeenMenu { area, find: menu.find.clone(), items, columns, before, picked: menu.picked, sure: menu.sure, count })
    }

    // --------------------------------------------------------------
    // What's done there.
    // --------------------------------------------------------------

    pub(super) fn open_menu(&mut self) {
        self.power = None;
        self.menu = Some(self.new_menu());
        self.look_under_pointer();
    }

    pub(super) fn toggle_menu(&mut self) {
        self.press_beside_popups(None);
        if self.menu.is_some() { self.close_panels() } else { self.open_menu() }
    }

    /// The pointer moved, on the menu perhaps.
    pub(super) fn point_at_menu(&mut self) {
        let (x, y) = self.pointer;
        let Some(seen) = self.seen_menu() else { return };
        if let (Some(index), Some(menu)) = (seen.at(x, y), &mut self.menu) {
            menu.pick(index);
        }
    }

    pub(super) fn press_menu(&mut self, code: u32) -> bool {
        let (x, y) = self.pointer;
        let first = code == LEFT_BUTTON;
        let Some(seen) = self.seen_menu().filter(|seen| seen.area.has(x, y)) else { return false };
        if first && find_areas(seen.area).0.has(x, y) {
            self.grab = Grab::Find;
            self.press_find(false);
        }
        if first && seen.at(x, y).is_some() {
            self.point_at_menu();
            self.choose();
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
        let count = self.seen_menu().map_or(0, |menu| menu.count);
        let Some(menu) = &mut self.menu else { return true };
        let most = count.div_ceil(columns).saturating_sub(rows);
        menu.first = menu.first.saturating_add_signed(-steps as isize).min(most);
        self.point_at_menu();
        true
    }

    /// Go from what's picked to another: by one, or by a row.
    fn pick_by(&mut self, steps: isize, by_row: bool) {
        let (columns, rows) = self.grid();
        let Some(count) = self.seen_menu().map(|seen| seen.count) else { return };
        let Some(menu) = &mut self.menu else { return };
        let last = count.saturating_sub(1);
        let to = match menu.picked {
            picked if !by_row => picked.saturating_add_signed(steps).min(last),
            picked if steps < 0 => picked.checked_sub(columns).unwrap_or(picked),
            // (The last row may be shorter.)
            picked if picked / columns < last / columns => (picked + columns).min(last),
            picked => picked,
        };
        menu.pick(to);
        let row = to / columns;
        menu.first = menu.first.clamp((row + 1).saturating_sub(rows), row);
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
        self.close_panels();
    }

    /// A key goes down while the menu is open: nobody else gets it.
    pub(super) fn key_for_menu(&mut self, code: u32) {
        let (down, locked) = self.modifiers();
        let held = down | locked;
        let Some(menu) = &mut self.menu else { return };
        // (Without Shift or Control, the arrows are for the programs.)
        let plain = held & (SHIFT | CONTROL) == 0;
        match code {
            ESCAPE if menu.find.text().is_empty() => return self.close_panels(),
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

}

impl Menu {
    fn pick(&mut self, index: usize) {
        self.sure &= index == self.picked;
        self.picked = index;
    }
}

impl SeenMenu {
    pub fn draw(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        let area = self.area;
        let (find, words) = find_areas(area);
        look::draw_panel(to, find, ROUND_BUTTON, palette.sunk, 255, clip);
        icon::draw(to, Area::new(find.left + 12, find.top + 10, 16, 16), &icon::SEARCH, palette.faint, clip);
        self.find.draw(to, words, "Type to search", palette, clip);
        if self.count == 0 {
            font::write(to, find.left + 12, find.bottom + 14, "Nothing by that name", BODY, palette.faint, clip);
        }
        for (number, item, place) in self.places() {
            let picked = number == self.picked;
            let sure = picked && self.sure;
            if picked {
                look::draw_panel(to, place, ROUND_BUTTON, if sure { palette.danger } else { palette.soft }, 255, clip);
            }
            item.sign.draw(to, place.left + (place.width() - BIG_SIGN) / 2, place.top + 10, BIG_SIGN, clip);
            let name = font::shortened(if sure { ONCE_MORE } else { &item.name }, NOTE, place.width() - 4);
            let colour = if sure { palette.ground } else { palette.words };
            font::write_in(to, Area { top: place.top + 60, bottom: place.top + 60 + NOTE.line, ..place }, &name, NOTE, colour, clip);
        }
        // There are more than fit: how far down this is.
        if self.items.len() < self.count {
            let rows = self.items.len().div_ceil(self.columns) as i32;
            let all = Area::new(area.right - 7, find.bottom + 8, 3, rows * CELL.1);
            let at = |number: usize| all.top + all.height() * number as i32 / self.count as i32;
            look::draw_panel(to, Area { top: at(self.before), bottom: at(self.before + self.items.len()), ..all }, 1, palette.faint, 255, clip);
        }
    }
}
