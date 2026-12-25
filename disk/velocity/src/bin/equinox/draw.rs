//! What Equinox looks like: see design.md. While it draws, it notes what's
//! where, which is how a press is understood.

use velocity::files::{self, By, Entry, size};
use velocity::font::{self, BODY, LARGE, NOTE, TITLE};
use velocity::icon::{self, Icon};
use velocity::parts::{self, Height, State};
use velocity::picture::{Area, Picture, mix};
use velocity::search;
use velocity::server::look::draw_panel;
use velocity::style::{Palette, ROUND_BUTTON, ROUND_SMALL, SIGNS};
use velocity::text::page::fold;
use velocity::{clock, sys};

use crate::{About, Action, Answer, Equinox, Over, Place, Press, Question};

const SIDE: i32 = 184;
const TOOLS: i32 = 52;
const HEAD: i32 = 32;
const CELL: (i32, i32) = (112, 116);
const ROW: i32 = 40;
/// Room below for the bar that floats there.
const BELOW: i32 = 72;
const PICTURE: i32 = 56;
/// The panel with all about something, at the right.
const INFO: i32 = 240;
/// The field for searching, and the room for what's typed there.
const SEEK: i32 = 200;
pub const SEEK_ROOM: i32 = SEEK - 34 - 30;

/// Whether that's at the side, where the places are.
pub fn is_side(at: Option<(i32, i32)>) -> bool {
    at.is_some_and(|(x, _)| x < SIDE)
}

/// Where the things in the folder are.
#[derive(Clone, Copy)]
pub struct Layout {
    /// What can be seen of them.
    pub area: Area,
    pub grid: bool,
    pub columns: i32,
}

impl Layout {
    pub fn of(window: Area, grid: bool, info: bool) -> Layout {
        let top = TOOLS + if grid { 0 } else { HEAD };
        let area = Area { left: SIDE, top, right: (window.right - if info { INFO } else { 0 }).max(SIDE + 120), bottom: window.bottom.max(top) };
        Layout { area, grid, columns: if grid { ((area.width() - 32) / CELL.0).max(1) } else { 1 } }
    }

    fn step(&self) -> i32 {
        if self.grid { CELL.1 + 12 } else { ROW }
    }

    pub fn length(&self, count: usize) -> i32 {
        (count as i32 + self.columns - 1) / self.columns * self.step() + BELOW + 12
    }

    pub fn most(&self, count: usize) -> i32 {
        (self.length(count) - self.area.height()).max(0)
    }

    pub fn place(&self, index: usize, shift: i32) -> Area {
        let (column, row) = (index as i32 % self.columns, index as i32 / self.columns);
        let width = (self.area.width() - 32) / self.columns;
        let height = if self.grid { CELL.1 } else { ROW };
        Area::new(self.area.left + 16 + column * width, self.area.top + 4 + row * self.step() - shift, width, height)
    }

    /// `shift`, or as much more or less that it can be seen.
    pub fn to_see(&self, index: usize, shift: i32) -> i32 {
        let place = self.place(index, 0);
        let lowest = place.bottom + BELOW - self.area.bottom;
        shift.max(lowest).min(place.top - self.area.top - 4).max(0)
    }

    /// How many fit, for the keys that turn pages.
    pub fn page(&self) -> usize {
        ((self.area.height() - BELOW) / self.step() * self.columns).max(self.columns) as usize
    }

    fn scrollbar(&self, count: usize, shift: i32) -> (Area, Option<Area>) {
        let track = Area { left: self.area.right - 10, right: self.area.right - 4, top: self.area.top + 4, bottom: self.area.bottom - 8 };
        (track, parts::scrollbar(track, shift, self.length(count), self.area.height()))
    }

    /// How far down it is if the scrollbar is pulled to `y`.
    pub fn pulled(&self, count: usize, y: i32) -> i32 {
        let (track, bar) = self.scrollbar(count, 0);
        let Some(bar) = bar else { return 0 };
        let free = (track.height() - bar.height()).max(1);
        let down = (y - track.top - bar.height() / 2).clamp(0, free);
        (down as i64 * self.most(count) as i64 / free as i64) as i32
    }

    /// Where a name is written, and changed.
    pub fn name(&self, place: Area) -> Area {
        if self.grid {
            Area { top: place.top + 12 + PICTURE + 8, bottom: place.top + 12 + PICTURE + 32, left: place.left + 4, right: place.right - 4 }
        } else {
            Area { left: place.left + 36, right: place.right - columns(place) - 8, top: place.top + 8, bottom: place.bottom - 8 }
        }
    }
}

/// How much of a row the size and the date take. Where it's narrow, there's
/// only the name.
fn columns(row: Area) -> i32 {
    if row.width() >= 400 { SIZE + WHEN } else { 0 }
}
const SIZE: i32 = 96;
const WHEN: i32 = 132;

/// How it's drawn, for all below.
struct Pen<'a> {
    to: &'a mut Picture,
    palette: Palette,
    hits: Vec<(Area, Press)>,
    mouse: Option<(i32, i32)>,
    /// What was pressed, while it's held.
    pressed: bool,
    whole: Area,
}

impl Pen<'_> {
    fn over(&self, area: Area) -> bool {
        self.mouse.is_some_and(|(x, y)| area.has(x, y))
    }

    fn state(&self, area: Area, chosen: bool) -> State {
        let on = self.over(area);
        State { on, chosen, pressed: on && self.pressed, reached: false }
    }

    fn hit(&mut self, area: Area, press: Press) {
        self.hits.push((area, press));
    }

    fn write(&mut self, x: i32, area: Area, text: &str, style: font::Style, colour: u32, clip: Area) {
        font::write(self.to, x, area.top + (area.height() - style.line) / 2, text, style, colour, clip);
    }
}

/// Draw everything. Where one can press, the topmost last.
pub fn draw(equinox: &Equinox, to: &mut Picture) -> Vec<(Area, Press)> {
    let palette = Palette::of(&equinox.settings);
    let whole = to.whole();
    // Under a menu or a question nothing else is reached.
    let covered = !matches!(equinox.over, Over::None | Over::Naming(_));
    let mouse = equinox.mouse;
    let mut pen = Pen { to, palette, hits: Vec::new(), mouse: mouse.filter(|_| !covered), pressed: equinox.pressed, whole };
    pen.to.fill(whole, palette.ground);
    let layout = Layout::of(whole, equinox.is_grid(), equinox.info);
    things(equinox, &mut pen, layout);
    if equinox.info {
        info(equinox, &mut pen, layout);
    }
    side(equinox, &mut pen);
    tools(equinox, &mut pen);
    if !covered {
        bar(equinox, &mut pen, layout);
    }
    pen.mouse = mouse;
    match &equinox.over {
        Over::Menu { at, actions, reached } => menu(&mut pen, *at, actions, *reached, equinox.hidden),
        Over::Ask(question, reached) => ask(equinox, &mut pen, question, *reached),
        Over::Naming(_) | Over::None => {}
    }
    pen.hits
}

fn side(equinox: &Equinox, pen: &mut Pen) {
    let area = Area { left: 0, top: 0, right: SIDE, bottom: pen.whole.bottom };
    pen.to.fill(area, pen.palette.sunk);
    pen.hit(area, Press::Nothing);
    let (above, below) = equinox.places();
    let lowest = area.bottom - 60 - below.len() as i32 * 32;
    let split = lowest.max(12 + above.len() as i32 * 32);
    // The pinned ones have what's between; the wheel gets to those that don't
    // fit.
    let start = 12 + above.len() as i32 * 32 + 16;
    let fit = ((split - 8 - start) / 32).max(0) as usize;
    let pins = equinox.pinned();
    let skip = equinox.pins_shift.min(pins.len().saturating_sub(fit));
    let pins: Vec<(&Icon, String, Place)> = pins.into_iter().skip(skip).take(fit).map(|path| (&icon::FOLDER_SIGN, equinox.name_of(&path), Place::Folder(path))).collect();
    let rows = |start: i32, count: usize| (0..count as i32).map(move |row| start + row * 32);
    let tops = rows(12, above.len()).chain(rows(start, pins.len())).chain(rows(split, below.len()));
    // What was found belongs to the folder that was looked through.
    let here = if let Place::Found { folder, .. } = &equinox.place { Place::Folder(folder.clone()) } else { equinox.place.clone() };
    for ((icon, name, place), top) in above.iter().chain(&pins).chain(&below).zip(tops) {
        let row = Area::new(8, top, SIDE - 16, 32);
        let chosen = *place == here;
        let state = pen.state(row, chosen);
        if chosen || state.on {
            let under = if chosen { pen.palette.soft } else { mix(pen.palette.sunk, pen.palette.words, 14) };
            draw_panel(pen.to, row, ROUND_SMALL, mix(under, pen.palette.words, if state.pressed { 30 } else { 0 }), 255, area);
        }
        icon::draw(pen.to, Area::new(row.left + 8, row.top + 8, 16, 16), icon, pen.palette.accent, area);
        let style = if chosen { TITLE } else { BODY };
        let name = font::shortened(name, style, row.width() - 44);
        pen.write(row.left + 36, row, &name, style, pen.palette.words, area);
        pen.hit(row, Press::Go(place.clone()));
    }
    // How full it is here.
    let here = match &equinox.place {
        Place::Folder(folder) | Place::Found { folder, .. } => folder.clone(),
        Place::Trash => files::home(),
    };
    let top = split + below.len() as i32 * 32 + 8;
    if let Some((free, all)) = sys::space(&here).filter(|(_, all)| *all > 0) {
        font::write(pen.to, 16, top, &format!("{} free of {}", size(free), size(all)), NOTE, pen.palette.faint, area);
        let track = Area::new(16, top + 24, SIDE - 32, 4);
        let (line, much) = pen.palette.line;
        draw_panel(pen.to, track, 2, line, much, area);
        let used = (track.width() as f64 * (1.0 - free as f64 / all as f64)) as i32;
        let nearly_full = free < all / 20;
        draw_panel(pen.to, Area { right: track.left + used.max(4), ..track }, 2, if nearly_full { pen.palette.danger } else { pen.palette.accent }, 255, area);
    }
}

fn tools(equinox: &Equinox, pen: &mut Pen) {
    let area = Area { left: SIDE, top: 0, right: pen.whole.right, bottom: TOOLS };
    pen.to.fill(area, pen.palette.ground);
    pen.hit(area, Press::Nothing);
    let button = |pen: &mut Pen, left: i32, icon: &Icon, chosen: bool, usable: bool, press: Press| {
        let area = Area::new(left, 10, 32, 32);
        let state = pen.state(area, chosen);
        parts::icon_button(pen.to, area, icon, state, usable, &pen.palette, area);
        if usable {
            pen.hit(area, press);
        }
    };
    button(pen, SIDE + 12, &icon::BACK, false, !equinox.before.is_empty(), Press::Back);
    button(pen, SIDE + 48, &icon::ON, false, !equinox.after.is_empty(), Press::On);
    let mut right = area.right - 12 - 32;
    if matches!(equinox.place, Place::Folder(_)) {
        button(pen, right, &icon::PLUS, false, true, Press::Do(Action::NewFolder));
        right -= 40;
    }
    button(pen, right, &icon::LIST, !equinox.is_grid(), true, Press::Grid(false));
    button(pen, right - 36, &icon::GRID, equinox.is_grid(), true, Press::Grid(true));
    // The way here, or the last part of it.
    let mut room = Area { left: SIDE + 92, right: right - 48, ..area };
    if equinox.place != Place::Trash {
        let found = matches!(equinox.place, Place::Found { .. });
        if room.width() >= SEEK + 120 {
            room.right -= SEEK + 16;
            seek(equinox, pen, Area::new(room.right + 12, 10, SEEK, 32));
        } else if equinox.seeking || found {
            // There's no room for both.
            return seek(equinox, pen, Area { left: room.left, right: room.right + 4, top: 10, bottom: 42 });
        } else {
            room.right -= 36;
            let small = Area::new(room.right + 4, 10, 32, 32);
            let state = pen.state(small, false);
            parts::icon_button(pen.to, small, &icon::SEARCH, state, true, &pen.palette, small);
            pen.hit(small, Press::Seek(small));
        }
    }
    let steps = equinox.steps();
    let last = steps.len() - 1;
    let width = |at: usize| font::width(&steps[at].0, if at == last { TITLE } else { BODY });
    let (mut first, mut all) = (last, width(last));
    while first > 0 && all + width(first - 1) + 24 <= room.width() - if first > 1 { 32 } else { 0 } {
        first -= 1;
        all += width(first) + 24;
    }
    let mut left = room.left;
    if first > 0 {
        pen.write(left, area, "…", BODY, pen.palette.faint, room);
        icon::draw(pen.to, Area::new(left + 17, 20, 12, 12), &icon::ON, pen.palette.faint, room);
        left += 32;
    }
    for (at, (name, place)) in steps.iter().enumerate().skip(first) {
        let style = if at == last { TITLE } else { BODY };
        let name = font::shortened(name, style, room.right - left);
        let part = Area { left: left - 4, right: left + font::width(&name, style) + 4, top: 12, bottom: 40 };
        let colour = if at == last || pen.over(part) { pen.palette.words } else { pen.palette.faint };
        pen.write(left, area, &name, style, colour, room);
        if at < last {
            pen.hit(part.within(room), Press::Go(place.clone()));
            icon::draw(pen.to, Area::new(part.right + 2, 20, 12, 12), &icon::ON, pen.palette.faint, room);
        }
        left = part.right + 20;
    }
}

fn seek(equinox: &Equinox, pen: &mut Pen, area: Area) {
    let palette = pen.palette;
    if equinox.seeking {
        draw_panel(pen.to, area.grown(2), ROUND_BUTTON + 2, palette.accent, 255, pen.whole);
    }
    draw_panel(pen.to, area, ROUND_BUTTON, palette.sunk, 255, area);
    icon::draw(pen.to, Area::new(area.left + 10, area.top + 8, 16, 16), &icon::SEARCH, palette.faint, area);
    let inner = Area { left: area.left + 34, right: area.right - 30, ..area };
    let text = equinox.seek.text();
    // (Without the keys there's no cursor in it.)
    if equinox.seeking {
        equinox.seek.draw(pen.to, inner, "Search", &palette, area);
    } else {
        let (words, colour) = if text.is_empty() { ("Search", palette.faint) } else { (text, palette.words) };
        pen.write(inner.left, inner, words, BODY, colour, inner);
    }
    pen.hit(area, Press::Seek(inner));
    if !text.is_empty() {
        let end = Area::new(area.right - 28, area.top + 4, 24, 24);
        let colour = if pen.over(end) { palette.words } else { palette.faint };
        icon::draw(pen.to, end.grown(-6), &icon::CLOSE, colour, area);
        pen.hit(end, Press::EndSeek);
    }
}

/// All about what's chosen, or about the folder.
fn info(equinox: &Equinox, pen: &mut Pen, layout: Layout) {
    let About { entry, name, what, facts, start } = equinox.about();
    let palette = pen.palette;
    let area = Area { left: layout.area.right, right: pen.whole.right, top: TOOLS, bottom: pen.whole.bottom };
    pen.to.fill(area, palette.ground);
    pen.hit(area, Press::Nothing);
    let (line, much) = palette.line;
    draw_panel(pen.to, Area { right: area.left + 1, ..area }, 0, line, much, area);
    let inner = Area { left: area.left + 16, right: area.right - 16, ..area };
    let mut top = area.top + 16;
    match &entry {
        Some(entry) => picture(pen, entry, inner.left + (inner.width() - 64) / 2, top, area),
        None => icon::draw(pen.to, Area::new(inner.left + (inner.width() - 40) / 2, top + 8, 40, 40), if equinox.place == Place::Trash { &icon::TRASH } else { &icon::FOLDER_SIGN }, palette.accent, area),
    }
    top += PICTURE + 12;
    // The whole name, in as many rows as it needs, but not without end.
    const ROWS: usize = 4;
    let rows = folded(&name, TITLE, inner.width());
    for (at, row) in rows.iter().enumerate().take(ROWS) {
        let row = if at + 1 == ROWS && rows.len() > ROWS { font::shortened(&format!("{row}……"), TITLE, inner.width()) } else { row.to_string() };
        font::write_in(pen.to, Area::new(inner.left, top, inner.width(), 20), row.trim_end(), TITLE, palette.words, area);
        top += 20;
    }
    font::write_in(pen.to, Area::new(inner.left, top + 2, inner.width(), 16), &what, NOTE, palette.faint, area);
    top += 34;
    for (what, fact) in &facts {
        font::write(pen.to, inner.left, top, what, NOTE, palette.faint, area);
        let left = inner.left + 80;
        font::write(pen.to, left, top, &font::shortened(fact, NOTE, inner.right - left), NOTE, palette.words, area);
        top += 24;
    }
    let Some(start) = start else { return };
    let small = font::even(11);
    let text = start.replace('\t', "    ");
    let text = text.lines().flat_map(|line| folded(line, small, inner.width() - 24));
    let rows = ((area.bottom - 16 - top - 8 - 20) / small.line).clamp(0, 16) as usize;
    let text: Vec<String> = text.take(rows).collect();
    if text.is_empty() {
        return;
    }
    let paper = Area::new(inner.left, top + 8, inner.width(), text.len() as i32 * small.line + 20);
    draw_panel(pen.to, paper, ROUND_BUTTON, palette.sunk, 255, area);
    for (row, line) in text.iter().enumerate() {
        let line: String = line.chars().map(|one| if one.is_control() { ' ' } else { one }).collect();
        font::write(pen.to, paper.left + 12, paper.top + 10 + row as i32 * small.line, &line, small, palette.words, paper);
    }
}

/// `text` in rows that aren't wider than `room`.
fn folded(text: &str, style: font::Style, room: i32) -> Vec<String> {
    let folds = fold(text, room as f32, &font::Ruler::new(style));
    let starts = std::iter::once(0).chain(folds.iter().map(|at| *at as usize));
    let ends = folds.iter().map(|at| *at as usize).chain([text.len()]);
    starts.zip(ends).map(|(from, to)| text[from..to].to_string()).collect()
}

/// A name, with what was looked for marked.
fn write_name(equinox: &Equinox, pen: &mut Pen, mut left: i32, area: Area, name: &str, clip: Area) {
    let palette = pen.palette;
    let marks = if let Place::Found { words, .. } = &equinox.place { search::marks(name, words) } else { Vec::new() };
    let mut at = 0;
    for (from, to) in marks {
        pen.write(left, area, &name[at..from], BODY, palette.words, clip);
        left += font::width(&name[at..from], BODY);
        pen.write(left, area, &name[from..to], TITLE, palette.accent, clip);
        left += font::width(&name[from..to], TITLE);
        at = to;
    }
    pen.write(left, area, &name[at..], BODY, palette.words, clip);
}

/// A folder, or a sheet of paper with what kind it is.
fn picture(pen: &mut Pen, entry: &Entry, left: i32, top: i32, clip: Area) {
    let palette = pen.palette;
    if entry.folder {
        let behind = mix(palette.ground, palette.accent, 184);
        draw_panel(pen.to, Area::new(left + 4, top + 4, 28, 24), ROUND_SMALL, behind, 255, clip);
        draw_panel(pen.to, Area::new(left + 4, top + 11, 56, 24), ROUND_SMALL, behind, 255, clip);
        draw_panel(pen.to, Area::new(left + 4, top + 16, 56, 36), ROUND_SMALL, palette.accent, 255, clip);
        return;
    }
    let sheet = Area::new(left + 10, top, 44, PICTURE);
    draw_panel(pen.to, sheet.grown(1), ROUND_SMALL + 1, palette.line.0, palette.line.1 * 2, clip);
    draw_panel(pen.to, sheet, ROUND_SMALL, palette.raised, 255, clip);
    let end = &entry.name[files::stem(&entry.name, false)..];
    let kind = end.trim_start_matches('.').to_uppercase();
    if (1..=4).contains(&kind.chars().count()) {
        let which = kind.bytes().fold(7u32, |sum, byte| sum.wrapping_mul(31) ^ byte as u32) as usize % SIGNS.len();
        let label = Area { top: sheet.bottom - 26, bottom: sheet.bottom - 8, left: sheet.left + 4, right: sheet.right - 4 };
        draw_panel(pen.to, label, 4, SIGNS[which], 255, clip);
        font::write_in(pen.to, label, &kind, NOTE, 0xFFFFFF, clip.within(label));
    } else {
        for row in 0..4 {
            draw_panel(pen.to, Area::new(sheet.left + 10, sheet.top + 16 + row * 8, if row == 3 { 14 } else { 24 }, 2), 1, palette.line.0, palette.line.1 * 2, clip);
        }
    }
}

fn things(equinox: &Equinox, pen: &mut Pen, layout: Layout) {
    let palette = pen.palette;
    let clip = layout.area.within(pen.whole);
    pen.hit(Area { top: TOOLS, ..layout.area }, Press::Empty);
    if !layout.grid {
        head(equinox, pen, layout);
    }
    if equinox.entries.is_empty() {
        let words = match (&equinox.trouble, &equinox.place) {
            (Some(trouble), _) => trouble.clone(),
            (None, Place::Trash) => "The Trash is empty".into(),
            (None, Place::Folder(_)) => "Nothing in here yet".into(),
            (None, Place::Found { .. }) if equinox.search.is_some() => if equinox.is_long() { "Searching…".into() } else { String::new() },
            (None, Place::Found { .. }) => "Nothing found".into(),
        };
        font::write_in(pen.to, Area { bottom: layout.area.bottom - 40, ..layout.area }, &words, BODY, palette.faint, clip);
    }
    let naming = match &equinox.over {
        Over::Naming(naming) => Some(naming),
        _ => None,
    };
    let mut bubble = None;
    // Only those that can be seen: there may be thousands.
    let first = (equinox.shift / layout.step() * layout.columns) as usize;
    for (index, entry) in equinox.entries.iter().enumerate().skip(first) {
        let place = layout.place(index, equinox.shift);
        if place.top >= clip.bottom {
            break;
        }
        let chosen = equinox.chosen.contains(&entry.path);
        let state = pen.state(place.within(clip), chosen);
        let under = if chosen { palette.soft } else if state.on { mix(palette.ground, palette.words, 12) } else { palette.ground };
        if chosen || state.on {
            draw_panel(pen.to, place, ROUND_BUTTON, under, 255, clip);
        }
        // Where the arrows start from, if that isn't seen anyway.
        if equinox.at.as_ref() == Some(&entry.path) && equinox.chosen.len() != 1 && equinox.by_keys {
            draw_panel(pen.to, place, ROUND_BUTTON, palette.accent, 255, clip);
            draw_panel(pen.to, place.grown(-2), ROUND_BUTTON - 2, under, 255, clip);
        }
        let own = naming.filter(|naming| naming.path == entry.path);
        let area = layout.name(place);
        if layout.grid {
            picture(pen, entry, place.left + (place.width() - 64) / 2, place.top + 12, clip);
            if own.is_none() {
                let name = font::shortened(&entry.name, BODY, area.width());
                let left = area.left + (area.width() - font::width(&name, BODY)) / 2;
                write_name(equinox, pen, left, area, &name, clip);
            }
        } else {
            let (sign, colour) = if entry.folder { (&icon::FOLDER_SIGN, palette.accent) } else { (&icon::DOCUMENT, palette.faint) };
            icon::draw(pen.to, Area::new(place.left + 12, place.top + 12, 16, 16), sign, colour, clip);
            if own.is_none() {
                let name = font::shortened(&entry.name, BODY, area.width());
                write_name(equinox, pen, area.left, place, &name, clip);
            }
            if columns(place) > 0 {
                let size = if let Place::Found { .. } = equinox.place {
                    let folder = entry.path.parent().map(|folder| equinox.name_of(folder)).unwrap_or_default();
                    font::shortened(&folder, NOTE, SIZE)
                } else if entry.folder {
                    equinox.count(entry)
                } else {
                    size(entry.size)
                };
                pen.write(place.right - WHEN - 24 - font::width(&size, NOTE), place, &size, NOTE, palette.faint, clip);
                let when = clock::when(entry.changed, equinox.now, equinox.settings.zone, equinox.settings.twelve_hours);
                pen.write(place.right - WHEN, place, &when, NOTE, palette.faint, clip);
            }
        }
        pen.hit(place.within(clip), Press::Thing(index));
        if let Some(naming) = own {
            // It grows with the name, as far as there's room.
            let wide = (font::width(naming.field.text(), BODY) + 24).clamp(area.width().min(96), area.width());
            let area = if layout.grid { Area::new(area.left + (area.width() - wide) / 2, area.top, wide, area.height()) } else { area };
            let colour = if naming.fault.is_some() { palette.danger } else { palette.accent };
            draw_panel(pen.to, area.grown(2), ROUND_SMALL + 2, colour, 255, clip);
            draw_panel(pen.to, area, ROUND_SMALL, palette.raised, 255, clip);
            let inner = Area { left: area.left + 8, right: area.right - 8, ..area };
            naming.field.draw(pen.to, inner, "", &palette, clip);
            pen.hit(area.within(clip), Press::Field(inner));
            bubble = naming.fault.as_ref().map(|fault| (area, fault));
        }
    }
    if let (_, Some(bar)) = layout.scrollbar(equinox.entries.len(), equinox.shift) {
        let grip = Area { left: layout.area.right - 14, right: layout.area.right, ..layout.area };
        let much = if pen.over(grip) || equinox.pulling { 140 } else { 70 };
        draw_panel(pen.to, bar, 3, mix(palette.ground, palette.words, much), 255, clip);
        pen.hit(grip, Press::Scrollbar);
    }
    if let Some((area, fault)) = bubble {
        let width = font::width(fault, NOTE) + 24;
        let left = area.left.min(pen.whole.right - width - 8).max(SIDE + 8);
        let top = if area.bottom + 44 < pen.whole.bottom { area.bottom + 10 } else { area.top - 42 };
        let area = Area::new(left, top, width, 32);
        parts::float(pen.to, area, Height::Near, &palette);
        font::write_in(pen.to, area, fault, NOTE, palette.danger, area);
    }
}

fn head(equinox: &Equinox, pen: &mut Pen, layout: Layout) {
    let row = Area::new(layout.area.left + 16, TOOLS, layout.area.width() - 32, HEAD);
    let when = if equinox.place == Place::Trash { "Thrown away" } else { "Changed" };
    let mut columns_ = vec![("Name", By::Name, row.left + 36)];
    if columns(row) > 0 {
        // (One can't sort by the folder, so that's only a heading.)
        if let Place::Found { .. } = equinox.place {
            pen.write(row.right - WHEN - 24 - font::width("Folder", NOTE), row, "Folder", NOTE, pen.palette.faint, row);
        } else {
            columns_.push(("Size", By::Size, row.right - WHEN - 24 - font::width("Size", NOTE)));
        }
        columns_.push((when, By::Changed, row.right - WHEN));
    }
    for (words, by, left) in columns_ {
        let width = font::width(words, NOTE);
        let area = Area { left: left - 8, right: left + width + 20, ..row };
        let counts = equinox.by == by;
        let colour = if counts || pen.over(area) { pen.palette.words } else { pen.palette.faint };
        pen.write(left, row, words, NOTE, colour, row);
        if counts {
            // Up or down.
            let (x, y) = (left + width + 5, row.top + HEAD / 2);
            for step in 0..4 {
                let y = if equinox.backwards { y + 2 - step } else { y - 2 + step };
                pen.to.fill(Area::new(x + 3 - step, y, step * 2 + 1, 1).within(row), colour);
            }
        }
        pen.hit(area, Press::Sort(by));
    }
}

/// What the bar below has: words, and what can be done.
fn bar(equinox: &Equinox, pen: &mut Pen, layout: Layout) {
    let Some((words, buttons)) = equinox.bar() else { return };
    let palette = pen.palette;
    // (Beside the panel, unless that leaves too little.)
    let right = if layout.area.width() < 400 { pen.whole.right } else { layout.area.right };
    let most = right - SIDE - 32;
    let named = |icons: bool| buttons.iter().map(|&(action, main)| parts::action_width(action.words(), icons && !main && action.icon().is_some()) + 4).sum::<i32>() + 12;
    // Where it's narrow, the icons go first, and then the words.
    let icons = named(true) + if words.is_empty() { 0 } else { 120 } <= most;
    let buttons_width = if buttons.is_empty() { 16 } else { named(icons) };
    let words = font::shortened(&words, BODY, most - buttons_width - 16);
    let words_width = if words.is_empty() { 0 } else { font::width(&words, BODY) + 16 };
    let width = (buttons_width + words_width).min(most);
    let area = Area::new(SIDE + (right - SIDE - width) / 2, pen.whole.bottom - 64, width, 48);
    parts::float(pen.to, area, Height::Near, &palette);
    pen.hit(area, Press::Nothing);
    let trouble = equinox.note.as_ref().is_some_and(|note| note.bad);
    pen.write(area.left + 16, area, &words, BODY, if trouble { palette.danger } else { palette.words }, area);
    let mut left = area.left + 8 + words_width;
    for (action, main) in buttons {
        let place = Area::new(left, area.top + 8, parts::action_width(action.words(), icons && !main && action.icon().is_some()), 32);
        let state = pen.state(place, main);
        if main {
            parts::button(pen.to, place, action.words(), state, &palette, area);
        } else {
            let colour = if action.is_dangerous() { palette.danger } else { palette.words };
            parts::action(pen.to, place, icons.then(|| action.icon()).flatten(), action.words(), colour, state, &palette, area);
        }
        pen.hit(place.within(area), Press::Do(action));
        left = place.right + 4;
    }
}

/// How high the lines between groups in a menu are.
const GAP: i32 = 9;

fn menu(pen: &mut Pen, at: (i32, i32), actions: &[Option<Action>], reached: Option<usize>, hidden: bool) {
    let palette = pen.palette;
    let height = actions.iter().map(|action| if action.is_some() { 32 } else { GAP }).sum::<i32>() + 16;
    let (left, top) = (at.0.min(pen.whole.right - 240).max(8), at.1.min(pen.whole.bottom - height - 8).max(8));
    let area = Area::new(left, top, 232, height);
    pen.hit(pen.whole, Press::Away);
    pen.hit(area, Press::Nothing);
    parts::float(pen.to, area, Height::Near, &palette);
    let mut top = area.top + 8;
    for (index, action) in actions.iter().enumerate() {
        let Some(action) = *action else {
            let (line, much) = palette.line;
            draw_panel(pen.to, Area::new(area.left + 20, top + 4, area.width() - 40, 1), 0, line, much, area);
            top += GAP;
            continue;
        };
        let row = Area::new(area.left + 8, top, area.width() - 16, 32);
        let state = State { reached: reached == Some(index), ..pen.state(row, false) };
        let words = if action == Action::Hidden && hidden { "Hide hidden files" } else { action.words() };
        let colour = if action.is_dangerous() { palette.danger } else { palette.words };
        parts::action(pen.to, row, action.icon(), words, colour, state, &palette, area);
        let keys = action.keys();
        pen.write(row.right - 12 - font::width(keys, NOTE), row, keys, NOTE, palette.faint, row);
        pen.hit(row, Press::Do(action));
        top += 32;
    }
}

fn ask(equinox: &Equinox, pen: &mut Pen, question: &Question, reached: usize) {
    let palette = pen.palette;
    let width = 420.min(pen.whole.width() - 16);
    let room = width - 48;
    let (heading, words, cards) = equinox.question(question);
    let height = 24 + 28 + 4 + 20 + if cards.is_empty() { 0 } else { 16 + 76 } + 24 + 32 + 24;
    let area = Area::new((pen.whole.width() - width) / 2, ((pen.whole.height() - height) / 2).max(8), width, height);
    pen.hit(pen.whole, Press::Nothing);
    parts::float(pen.to, area, Height::Far, &palette);
    let left = area.left + 24;
    font::write(pen.to, left, area.top + 24, &font::shortened(&heading, LARGE, room), LARGE, palette.words, area);
    font::write(pen.to, left, area.top + 56, &font::shortened(&words, BODY, room), BODY, palette.faint, area);
    for (index, (what, size, when)) in cards.iter().enumerate() {
        let half = (room - 12) / 2;
        let card = Area::new(left + index as i32 * (half + 12), area.top + 92, half, 76);
        draw_panel(pen.to, card, ROUND_BUTTON, palette.sunk, 255, area);
        let inner = card.grown(-12);
        font::write(pen.to, inner.left, card.top + 8, &font::shortened(what, NOTE, inner.width()), NOTE, palette.faint, inner.grown(4));
        font::write(pen.to, inner.left, card.top + 28, size, TITLE, palette.words, card);
        font::write(pen.to, inner.left, card.top + 50, when, NOTE, palette.faint, card);
    }
    let answers = question.answers();
    let top = area.bottom - 56;
    let mut right = area.right - 24;
    for (index, &answer) in answers.iter().enumerate().rev() {
        let width = font::width(answer.words(), TITLE) + 32;
        // The way out is on the left, away from the others.
        let place = if index == 0 { Area::new(left, top, width, 32) } else { Area::new(right - width, top, width, 32) };
        right = place.left - 8;
        let state = State { reached: index == reached && equinox.by_keys, ..pen.state(place, answer == Answer::KeepBoth) };
        if answer == Answer::Erase {
            // (Red, as the only one there is.)
            let palette = Palette { accent: palette.danger, on_accent: palette.ground, ground: palette.floating(), ..palette };
            parts::button(pen.to, place, answer.words(), State { chosen: true, ..state }, &palette, area);
        } else {
            let palette = Palette { ground: palette.floating(), ..palette };
            parts::button(pen.to, place, answer.words(), state, &palette, area);
        }
        pen.hit(place, Press::Answer(index));
    }
}
