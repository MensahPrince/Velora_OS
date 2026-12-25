//! A text as one sees it: in an area of a window, with its lines folded to fit
//! if one likes, and scrolled to where the cursor is.
//!
//! A program passes on the keys and the mouse, and does what `Did` says.

use super::{Change, Found, Place, Text};
use crate::field::Did;
use crate::font::{self, Ruler, Style};
use crate::parts;
use crate::picture::{Area, Picture, mix};
use crate::server::look::draw_panel;
use crate::style::Palette;
use crate::terminal::keys::{ALT, CONTROL, SHIFT, character};

/// What's free above the text and below it.
const MARGIN: i32 = 12;
/// How wide what's written at the most is, if it's to be read: longer lines
/// are hard to follow.
const COLUMN: i32 = 680;
const CURSOR: i32 = 2;

/// How it looks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Look {
    /// All letters are as wide.
    pub even: bool,
    pub size: u32,
    pub wrap: bool,
    pub numbers: bool,
}

pub const SMALLEST: u32 = 10;
pub const LARGEST: u32 = 32;

impl Look {
    pub fn of(code: bool) -> Look {
        Look { even: code, size: if code { 13 } else { 14 }, wrap: true, numbers: code }
    }

    fn style(&self) -> Style {
        if self.even { font::even(self.size) } else { font::plain(self.size) }
    }
}

pub struct Page {
    pub text: Text,
    look: Look,
    ruler: Ruler,
    area: Area,
    /// Where each line is folded, once that's known.
    folds: Vec<Option<Vec<u32>>>,
    /// How far down it is, and to the right if lines aren't folded.
    shift: i32,
    across: i32,
    /// Where up and down keep to.
    goal: Option<f32>,
    /// What Tab puts in.
    pub tab: String,
    /// What the mouse chooses while it's pulled: from this on, and whether by
    /// words or by lines.
    pulled: Option<((Place, Place), usize)>,
}

/// The rows of a page, one after the other.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Row {
    line: usize,
    /// Which part of the line it is, and what of it.
    part: usize,
    from: usize,
    to: usize,
}

impl Page {
    pub fn new(text: Text, look: Look, area: Area) -> Page {
        let ruler = Ruler::new(look.style());
        let mut page = Page { text, look, ruler, area, folds: Vec::new(), shift: 0, across: 0, goal: None, tab: "\t".into(), pulled: None };
        page.follow();
        page
    }

    pub fn look(&self) -> Look {
        self.look
    }

    pub fn set_look(&mut self, look: Look) {
        if look != self.look {
            let top = self.top();
            (self.look, self.ruler, self.across) = (look, Ruler::new(look.style()), 0);
            self.fold_all(top);
        }
    }

    pub fn set_area(&mut self, area: Area) {
        if area != self.area {
            let (top, room) = (self.top(), self.room());
            self.area = area;
            if self.room() != room {
                self.fold_all(top);
            } else {
                self.shift = self.shift.min(self.most());
            }
        }
    }

    /// Fold all lines anew, and have `top` at the top again.
    fn fold_all(&mut self, top: Place) {
        self.folds.iter_mut().for_each(|folds| *folds = None);
        self.follow();
        let shift = if top == Place::default() { 0 } else { self.row_of(top).1 as i32 * self.line() + MARGIN };
        self.shift = shift.clamp(0, self.most());
    }

    /// See what has changed in the text.
    fn follow(&mut self) {
        for Change { line, out, put } in std::mem::take(&mut self.text.changes) {
            self.folds.splice(line..line + out, std::iter::repeat_n(None, put));
        }
        let room = self.room();
        for (folds, line) in self.folds.iter_mut().zip(self.text.lines()) {
            if folds.is_none() {
                *folds = Some(room.map_or(Vec::new(), |room| fold(line, room as f32, &self.ruler)));
            }
        }
    }

    /// How high a row is.
    fn line(&self) -> i32 {
        self.look.style().line
    }

    /// The text's own area, beside the numbers.
    fn inner(&self) -> Area {
        let numbers = if self.look.numbers {
            let digits = self.text.lines().len().to_string().len() as i32;
            digits * self.digit() + 32
        } else {
            0
        };
        let left = self.area.left + if self.look.numbers { numbers.max(48) } else { 24 };
        Area { left, right: self.area.right - 24, ..self.area }
    }

    fn digit(&self) -> i32 {
        font::width("0", font::even(self.look.size))
    }

    /// How wide lines can be, if they're to be folded.
    fn room(&self) -> Option<i32> {
        let room = (self.inner().width() - CURSOR).max(40);
        self.look.wrap.then_some(if self.look.even { room } else { room.min(COLUMN * self.look.size as i32 / 14) })
    }

    fn rows(&self, line: usize) -> usize {
        1 + self.folds[line].as_ref().map_or(0, Vec::len)
    }

    fn length(&self) -> i32 {
        let rows: usize = (0..self.folds.len()).map(|line| self.rows(line)).sum();
        (rows as i32).saturating_mul(self.line()) + 2 * MARGIN
    }

    fn most(&self) -> i32 {
        (self.length() - self.area.height()).max(0)
    }

    fn row(&self, line: usize, part: usize) -> Row {
        let folds = self.folds[line].as_deref().unwrap_or(&[]);
        let from = if part == 0 { 0 } else { folds[part - 1] as usize };
        let to = folds.get(part).map_or(self.text.lines()[line].len(), |at| *at as usize);
        Row { line, part, from, to }
    }

    /// The row that a place is in, and how many are above it.
    fn row_of(&self, place: Place) -> (Row, usize) {
        let above: usize = (0..place.line).map(|line| self.rows(line)).sum();
        let part = self.folds[place.line].as_ref().map_or(0, |folds| folds.partition_point(|at| *at as usize <= place.at));
        (self.row(place.line, part), above + part)
    }

    /// The row with so many above it, or the last one.
    fn row_at(&self, mut above: usize) -> Row {
        for line in 0..self.folds.len() {
            let rows = self.rows(line);
            if above < rows {
                return self.row(line, above);
            }
            above -= rows;
        }
        let line = self.folds.len() - 1;
        self.row(line, self.rows(line) - 1)
    }

    fn next(&self, row: Row) -> Option<Row> {
        if row.part + 1 < self.rows(row.line) {
            Some(self.row(row.line, row.part + 1))
        } else {
            (row.line + 1 < self.folds.len()).then(|| self.row(row.line + 1, 0))
        }
    }

    /// What's at the top now.
    fn top(&self) -> Place {
        if self.shift == 0 || self.folds.is_empty() {
            return Place::default();
        }
        let row = self.row_at(((self.shift - MARGIN).max(0) / self.line()) as usize);
        Place::new(row.line, row.from)
    }

    /// How far into its row a place is.
    fn x(&self, row: Row, at: usize) -> f32 {
        self.text.lines()[row.line][row.from..at.clamp(row.from, row.to)].chars().fold(0.0, |x, letter| step(x, letter, &self.ruler))
    }

    /// The place in a row that's the nearest to `x`.
    fn nearest(&self, row: Row, x: f32) -> Place {
        let mut now = 0.0;
        let mut last = row.from;
        for (at, letter) in self.text.lines()[row.line][row.from..row.to].char_indices() {
            let next = step(now, letter, &self.ruler);
            last = row.from + at;
            if x < (now + next) / 2.0 {
                return Place::new(row.line, last);
            }
            now = next;
        }
        // (The end of a row that goes on is where the next one begins.)
        let goes_on = row.to < self.text.lines()[row.line].len();
        Place::new(row.line, if goes_on { last } else { row.to })
    }

    fn place_at(&self, x: i32, y: i32) -> Place {
        let down = y - self.area.top + self.shift - MARGIN;
        let row = self.row_at((down.max(0) / self.line()) as usize);
        self.nearest(row, (x - self.inner().left + self.across) as f32)
    }

    /// Scroll as little as is needed to have the cursor in sight.
    pub fn show_cursor(&mut self) {
        self.follow();
        let (row, above) = self.row_of(self.text.at());
        let top = MARGIN + above as i32 * self.line();
        let lowest = top + self.line() + MARGIN - self.area.height();
        self.shift = self.shift.max(lowest).min(top - MARGIN).clamp(0, self.most());
        let room = self.inner().width();
        let x = self.x(row, self.text.at().at) as i32;
        self.across = if self.look.wrap { 0 } else { self.across.max(x + 40 - room).min((x - 40).max(0)).max(0) };
    }

    /// Have the cursor in the middle, if it isn't in sight: when it goes
    /// somewhere far away.
    pub fn show_there(&mut self) {
        self.follow();
        let top = MARGIN + self.row_of(self.text.at()).1 as i32 * self.line();
        if top < self.shift + MARGIN || top + 2 * self.line() > self.shift + self.area.height() {
            self.shift = (top - self.area.height() / 3).clamp(0, self.most());
        }
        self.show_cursor();
    }

    /// After the text was changed or the cursor moved by something else.
    pub fn changed(&mut self) {
        self.goal = None;
        self.show_cursor();
    }

    pub fn scroll(&mut self, by: i32, across: bool) {
        if across && !self.look.wrap {
            self.across = (self.across + by).max(0);
        } else {
            self.shift = (self.shift + by).clamp(0, self.most());
        }
    }

    /// Up or down by so many rows, at the same distance from the left.
    fn climb(&mut self, by: isize, choosing: bool) {
        let at = self.text.at();
        let (row, above) = self.row_of(at);
        let x = self.goal.unwrap_or_else(|| self.x(row, at.at));
        let to = above as isize + by;
        let place = if to < 0 {
            Place::default()
        } else {
            let next = self.row_at(to as usize);
            if by > 0 && next == row { self.text.end() } else { self.nearest(next, x) }
        };
        self.text.go(place, choosing);
        self.goal = Some(x);
        self.show_cursor();
    }

    /// A key goes down, while `held` is held (see `terminal::keys`).
    pub fn key(&mut self, code: u32, held: u32) -> Did {
        let (shift, control) = (held & SHIFT != 0, held & CONTROL != 0);
        if held & ALT != 0 {
            return Did::Nothing;
        }
        let version = self.text.version();
        let (from, to) = self.text.chosen();
        let at = self.text.at();
        let page = ((self.area.height() - 2 * MARGIN) / self.line() - 1).max(1) as isize;
        let go = match code {
            UP | DOWN if control => {
                self.scroll(if code == UP { -self.line() } else { self.line() }, false);
                return Did::Moved;
            }
            UP | DOWN | PAGE_UP | PAGE_DOWN => {
                self.climb(match code { UP => -1, DOWN => 1, PAGE_UP => -page, _ => page }, shift);
                return Did::Moved;
            }
            BACK if from != to && !shift && !control => from,
            ON if from != to && !shift && !control => to,
            BACK => self.text.before(at, control),
            ON => self.text.behind(at, control),
            HOME if control => Place::default(),
            END if control => self.text.end(),
            HOME => {
                // To where the row begins; in a line that's further in, first
                // to where its words do.
                let row = self.row_of(at).0;
                let line = &self.text.lines()[at.line];
                let words = line.len() - line.trim_start().len();
                Place::new(at.line, if row.part == 0 && at.at != words && words < row.to { words } else { row.from })
            }
            END => {
                let row = self.row_of(at).0;
                self.nearest(row, f32::MAX)
            }
            _ => {
                match code {
                    DELETE if shift => return self.cut(),
                    INSERT if shift => return Did::Paste,
                    INSERT if control => return self.copy(),
                    BACKSPACE | DELETE => self.text.erase(code == DELETE, control),
                    ENTER | ENTER_TOO if !control => self.text.new_line(),
                    TAB if control => return Did::Nothing,
                    TAB if shift || from.line != to.line => {
                        let tab = self.tab.clone();
                        self.text.shift_lines(shift, &tab);
                    }
                    TAB if self.tab == "\t" => self.text.type_in('\t'),
                    TAB => {
                        // As many as bring it to the next step.
                        let before = self.text.lines()[from.line][..from.at].chars().count();
                        let count = self.tab.len() - before % self.tab.len();
                        self.text.insert(&" ".repeat(count));
                    }
                    _ if control => match (character(code, 0), shift) {
                        (Some('a'), false) => {
                            let end = self.text.end();
                            self.text.choose(Place::default(), end);
                            return Did::Moved;
                        }
                        (Some('c'), false) => return self.copy(),
                        (Some('x'), false) => return self.cut(),
                        (Some('v'), false) => return Did::Paste,
                        (Some('z'), false) => self.text.undo(),
                        (Some('z'), true) | (Some('y'), false) => self.text.redo(),
                        _ => return Did::Nothing,
                    },
                    _ => match character(code, held) {
                        Some(letter) => self.text.type_in(letter),
                        None => return Did::Nothing,
                    },
                }
                self.changed();
                return if self.text.version() != version { Did::Changed } else { Did::Moved };
            }
        };
        self.text.go(go, shift);
        self.changed();
        Did::Moved
    }

    pub fn copy(&self) -> Did {
        let (from, to) = self.text.chosen();
        if from == to { Did::Moved } else { Did::Copy(self.text.between(from, to)) }
    }

    pub fn cut(&mut self) -> Did {
        let Did::Copy(text) = self.copy() else { return Did::Moved };
        self.text.erase(false, false);
        self.changed();
        Did::Cut(text)
    }

    /// The button goes down, for the `times`th time at one place.
    pub fn press(&mut self, x: i32, y: i32, times: usize, choosing: bool) {
        let place = self.place_at(x, y);
        let start = if choosing { let from = self.text.from; (from, from) } else { (place, place) };
        let by = (times.max(1) - 1) % 3;
        self.pulled = Some((self.around(start, by), by));
        self.pull(x, y);
    }

    /// The word or the line that something is in.
    fn around(&self, (from, to): (Place, Place), by: usize) -> (Place, Place) {
        match by {
            0 => (from, to),
            1 => (self.text.word(from).0, self.text.word(to).1),
            _ => {
                let end = if to.line + 1 < self.text.lines().len() { Place::new(to.line + 1, 0) } else { self.text.end() };
                (Place::new(from.line, 0), end)
            }
        }
    }

    /// The mouse is here, with the button down.
    pub fn pull(&mut self, x: i32, y: i32) {
        let Some((start, by)) = self.pulled else { return };
        let place = self.place_at(x, y);
        let here = self.around((place, place), by);
        // From the far end of where it began.
        if place < start.0 { self.text.choose(start.1, here.0) } else { self.text.choose(start.0, here.1.max(start.1)) }
        self.goal = None;
        if y < self.area.top || y >= self.area.bottom {
            let far = if y < self.area.top { y - self.area.top } else { y - self.area.bottom + 1 };
            self.scroll(far.clamp(-60, 60), false);
        }
        if !self.look.wrap && (x < self.inner().left || x >= self.inner().right) {
            self.show_cursor();
        }
    }

    pub fn let_go(&mut self) {
        self.pulled = None;
    }

    pub fn is_pulled(&self) -> bool {
        self.pulled.is_some()
    }

    /// The other button: what's chosen stays if it's pressed.
    pub fn press_other(&mut self, x: i32, y: i32) {
        let place = self.place_at(x, y);
        let (from, to) = self.text.chosen();
        if from == to || place < from || place > to {
            self.text.go(place, false);
            self.goal = None;
        }
    }

    /// Where the cursor is, in the window.
    pub fn cursor(&self) -> (i32, i32) {
        let (row, above) = self.row_of(self.text.at());
        let x = self.inner().left - self.across + self.x(row, self.text.at().at) as i32;
        (x, self.area.top + MARGIN + above as i32 * self.line() - self.shift)
    }

    /// The line and the column of the cursor, as people count.
    pub fn position(&self) -> (usize, usize) {
        let at = self.text.at();
        (at.line + 1, self.text.lines()[at.line][..at.at].chars().count() + 1)
    }

    /// Where the bar at the right can be, and where it is.
    fn bar(&self) -> (Area, Option<Area>) {
        let track = Area { left: self.area.right - 10, right: self.area.right - 4, top: self.area.top + 4, bottom: self.area.bottom - 4 };
        (track, parts::scrollbar(track, self.shift, self.length(), self.area.height()))
    }

    /// Where the bar can be pressed, if there's one.
    pub fn grip(&self) -> Option<Area> {
        self.bar().1.map(|_| Area { left: self.area.right - 14, ..self.area })
    }

    /// The bar is pulled to here.
    pub fn pull_bar(&mut self, y: i32) {
        let (track, Some(bar)) = self.bar() else { return };
        let free = (track.height() - bar.height()).max(1);
        let down = (y - track.top - bar.height() / 2).clamp(0, free);
        self.shift = (down as i64 * self.most() as i64 / free as i64) as i32;
    }

    /// Draw it, with what was `found` marked. The cursor is there only if the
    /// keys go to it; `strong` is for the bar, when the mouse is on it.
    pub fn draw(&self, to: &mut Picture, found: &[Found], keys: bool, strong: bool, palette: &Palette) {
        let clip = self.area.within(to.whole());
        to.fill(clip, palette.ground);
        let (style, height, inner) = (self.look.style(), self.line(), self.inner());
        // (The cursor stands a little before the letter that it's at.)
        let text_clip = Area { left: if self.across > 0 { inner.left } else { inner.left - CURSOR }, right: self.area.right - 14, ..clip };
        let left = inner.left - self.across;
        let (from, end) = self.text.chosen();
        let at = self.text.at();
        let first = ((self.shift - MARGIN).max(0) / height) as usize;
        let mut top = self.area.top + MARGIN + first as i32 * height - self.shift;
        let mut row = Some(self.row_at(first));
        while let Some(now) = row.filter(|_| top < clip.bottom) {
            let line = &self.text.lines()[now.line];
            let band = Area { left: self.area.left, right: self.area.right, top, bottom: top + height };
            let own = now.line == at.line;
            if self.look.numbers {
                if own && from == end {
                    to.fill(band.within(clip), palette.sunk);
                }
                if now.part == 0 {
                    let number = (now.line + 1).to_string();
                    let x = inner.left - 16 - self.digit() * number.len() as i32;
                    font::write(to, x, top, &number, font::even(self.look.size), if own { palette.words } else { palette.faint }, band.within(clip));
                }
            }
            let goes_on = now.to < line.len();
            // What of this row is between two places, if anything.
            let part = |from: Place, to: Place| {
                let first = if from.line < now.line { now.from } else { from.at.max(now.from) };
                let last = if to.line > now.line { now.to } else { to.at.min(now.to) };
                // (Of an empty line there's only its end.)
                let there = from.line <= now.line && to.line >= now.line && (first < last || first == last && to.line > now.line && !goes_on);
                there.then(|| Area { left: left + self.x(now, first) as i32, right: left + self.x(now, last).ceil() as i32, top, bottom: top + height })
            };
            let current = |one: &Found| (one.from(), one.to()) == (from, end);
            let skip = found.partition_point(|one| (one.line, one.to) <= (now.line, now.from));
            let mut strongest = None;
            for one in found[skip..].iter().take_while(|one| (one.line, one.from) < (now.line, now.to)) {
                let Some(area) = part(one.from(), one.to()) else { continue };
                if current(one) {
                    strongest = Some(area);
                } else {
                    draw_panel(to, Area { top: top + 2, bottom: area.bottom - 2, ..area }, 3, palette.soft, 255, text_clip);
                }
            }
            if from < end
                && strongest.is_none()
                && let Some(mut area) = part(from, end)
            {
                // The end of a line can be chosen too.
                if end.line > now.line && !goes_on {
                    area.right += self.ruler.width(' ').ceil() as i32 + 2;
                }
                to.fill(area.within(text_clip), palette.soft);
            }
            let write = |to: &mut Picture, colour: u32, clip: Area| {
                let mut x = 0.0;
                for (index, words) in line[now.from..now.to].split('\t').enumerate() {
                    if index > 0 {
                        x = step(x, '\t', &self.ruler);
                    }
                    font::write_on(to, (left, top), x, words, style, colour, clip);
                    x = words.chars().fold(x, |x, letter| step(x, letter, &self.ruler));
                }
            };
            write(to, palette.words, text_clip);
            if let Some(area) = strongest {
                draw_panel(to, Area { top: top + 2, bottom: area.bottom - 2, ..area }, 3, palette.accent, 255, text_clip);
                write(to, palette.on_accent, area.within(text_clip));
            }
            if keys && own && at.at >= now.from && (at.at < now.to || at.at == now.to && !goes_on) {
                let x = left + self.x(now, at.at) as i32 - (at.at > now.from) as i32;
                let space = (height - self.look.size as i32 * 4 / 3) / 2;
                to.fill(Area { left: x, right: x + CURSOR, top: top + space, bottom: top + height - space }.within(text_clip), palette.accent);
            }
            top += height;
            row = self.next(now);
        }
        if let (_, Some(bar)) = self.bar() {
            draw_panel(to, bar, 3, mix(palette.ground, palette.words, if strong { 140 } else { 70 }), 255, clip);
        }
    }

    /// What there is to say when nothing is written yet.
    pub fn hint(&self, to: &mut Picture, words: &str, palette: &Palette) {
        font::write(to, self.inner().left + 3, self.area.top + MARGIN, words, self.look.style(), palette.faint, self.area);
    }
}

/// How far one is after another letter. Tabs go to the next of their stops.
fn step(x: f32, letter: char, ruler: &Ruler) -> f32 {
    if letter != '\t' {
        return x + ruler.width(letter);
    }
    // (Where letters aren't as wide as each other, a space is narrow.)
    let stop = ruler.width('0') * 4.0;
    ((x / stop + 0.01).floor() + 1.0) * stop
}

/// Where a line has to go on in the next row, to fit into `room`: before a
/// word if possible. What's empty at the end of a row may stick out.
pub fn fold(line: &str, room: f32, ruler: &Ruler) -> Vec<u32> {
    let mut folds = Vec::new();
    let mut x = 0.0;
    // Where this row began, the last word in it, and where one looks now.
    let (mut start, mut word, mut at) = (0, 0, 0);
    let mut before = ' ';
    while let Some(letter) = line[at..].chars().next() {
        if before.is_whitespace() && !letter.is_whitespace() || before == '-' && letter.is_alphanumeric() {
            word = at;
        }
        x = step(x, letter, ruler);
        if x > room && !letter.is_whitespace() && at > start {
            // The word goes to the next row; if it's longer than a row, a part.
            start = if word > start { word } else { at };
            folds.push(start as u32);
            (x, at, word, before) = (0.0, start, start, ' ');
            continue;
        }
        before = letter;
        at += letter.len_utf8();
    }
    folds
}

const BACKSPACE: u32 = 14;
const TAB: u32 = 15;
const ENTER: u32 = 28;
const ENTER_TOO: u32 = 96;
const HOME: u32 = 102;
const UP: u32 = 103;
const PAGE_UP: u32 = 104;
const BACK: u32 = 105;
const ON: u32 = 106;
const END: u32 = 107;
const DOWN: u32 = 108;
const PAGE_DOWN: u32 = 109;
const INSERT: u32 = 110;
const DELETE: u32 = 111;

#[cfg(test)]
mod tests {
    use super::super::Dice;
    use super::*;

    fn page(text: &str, look: Look) -> Page {
        Page::new(Text::new(text), look, Area::new(0, 40, 300, 200))
    }

    #[test]
    fn folds_between_words() {
        let ruler = Ruler::new(font::even(13));
        let wide = ruler.width('a');
        let rows = |line: &str, letters: usize| {
            let folds = fold(line, wide * letters as f32 + 0.5, &ruler);
            let ends: Vec<usize> = folds.iter().map(|at| *at as usize).chain([line.len()]).collect();
            [0].into_iter().chain(ends.clone()).zip(ends).map(|(from, to)| line[from..to].to_string()).collect::<Vec<_>>()
        };
        assert_eq!(rows("one two three", 8), ["one two ", "three"]);
        assert_eq!(rows("one two      three", 8), ["one two      ", "three"]);
        assert_eq!(rows("abcdefghijkl mn", 5), ["abcde", "fghij", "kl mn"]);
        assert_eq!(rows("a well-known-thing", 8), ["a well-", "known-", "thing"]);
        assert_eq!(rows("äöü äöü", 4), ["äöü ", "äöü"]);
        assert_eq!((rows("", 5), rows("ab", 0)), (vec![String::new()], vec!["a".to_string(), "b".to_string()]));
        // A tab is as wide as it takes to the next stop.
        assert_eq!(rows("\tab cd", 6), ["\tab ", "cd"]);
    }

    #[test]
    fn moves_through_rows() {
        let mut page = page("a long line that has to be folded because there's little room\n\n  end", Look::of(false));
        assert!(page.rows(0) >= 2);
        page.key(END, 0);
        let first = page.text.at();
        assert!(first.at + 1 == page.row(0, 0).to, "{first:?}");
        page.key(DOWN, 0);
        assert_eq!(page.row_of(page.text.at()).0.part, 1);
        (0..9).for_each(|_| _ = page.key(DOWN, 0));
        assert_eq!(page.text.at(), page.text.end());
        page.key(HOME, 0);
        assert_eq!(page.position(), (3, 3));
        page.key(HOME, 0);
        assert_eq!(page.position(), (3, 1));
        (0..9).for_each(|_| _ = page.key(UP, SHIFT));
        assert_eq!(page.text.chosen(), (Place::default(), Place::new(2, 0)));
    }

    #[test]
    fn chooses_with_the_mouse() {
        let mut page = page("one two\nthree\nfour", Look::of(true));
        let (wide, left) = (page.ruler.width('a'), page.inner().left);
        let at = |line: i32, letter: f32| (left + (letter * wide) as i32, 40 + MARGIN + line * 20 + 5);
        let chosen = |page: &Page| { let (from, to) = page.text.chosen(); page.text.between(from, to) };
        let (x, y) = at(0, 5.2);
        page.press(x, y, 1, false);
        assert_eq!((page.text.at(), chosen(&page)), (Place::new(0, 5), String::new()));
        page.press(x, y, 2, false);
        assert_eq!(chosen(&page), "two");
        let (x, y) = at(1, 2.0);
        page.pull(x, y);
        assert_eq!(chosen(&page), "two\nthree");
        page.press(x, y, 3, false);
        assert_eq!(chosen(&page), "three\n");
        let (x, y) = at(0, 1.0);
        page.pull(x, y);
        assert_eq!(chosen(&page), "one two\nthree\n");
        page.let_go();
        page.pull(0, 1000);
        assert_eq!(chosen(&page), "one two\nthree\n");
        page.press(2000, 2000, 1, true);
        assert_eq!(page.text.at(), page.text.end());
    }

    /// Whatever happens, all rows together are the text, the cursor is in
    /// sight, and what's kept of the layout is what it would be anew.
    #[test]
    fn stays_right_whatever_happens() {
        const KEYS: [u32; 24] = [30, 31, 57, 57, 28, 28, TAB, BACKSPACE, DELETE, UP, DOWN, BACK, ON, HOME, END, PAGE_UP, PAGE_DOWN, 44, 21, 30, 45, 48, 12, 20];
        for seed in 1..60 {
            let mut dice = Dice(seed * 104_729);
            let mut page = page("some words to begin with, enough for two rows or three\n\tand a tab", Look::of(seed % 2 == 0));
            page.tab = if seed % 3 == 0 { "    ".into() } else { "\t".into() };
            for _ in 0..150 {
                match dice.roll(12) {
                    0 => page.set_look(Look { even: dice.roll(2) == 0, size: 10 + dice.roll(20) as u32, wrap: dice.roll(3) > 0, numbers: dice.roll(2) == 0 }),
                    1 => page.set_area(Area::new(dice.roll(50) as i32, 40, 60 + dice.roll(600) as i32, 100 + dice.roll(400) as i32)),
                    2 => {
                        page.press(dice.roll(600) as i32, dice.roll(600) as i32, dice.roll(4), dice.roll(2) == 0);
                        page.pull(dice.roll(600) as i32, dice.roll(600) as i32);
                        page.let_go();
                    }
                    3 => page.scroll(dice.roll(400) as i32 - 200, dice.roll(2) == 0),
                    _ => {
                        let held = [0, 0, 0, SHIFT, CONTROL, SHIFT | CONTROL][dice.roll(6)];
                        if let Did::Paste = page.key(KEYS[dice.roll(24)], held) {
                            page.text.insert("pasted\nin two lines");
                            page.changed();
                        }
                        page.show_cursor();
                        let (x, y) = page.cursor();
                        assert!(y >= page.area.top && y + page.line() <= page.area.bottom.max(page.area.top + page.line()), "seed {seed}: {y}");
                        assert!(page.look.wrap || x >= page.inner().left, "seed {seed}: {x}");
                    }
                }
                assert_eq!(page.folds.len(), page.text.lines().len());
                let room = page.room();
                for (folds, line) in page.folds.iter().zip(page.text.lines()) {
                    let anew = room.map_or(Vec::new(), |room| fold(line, room as f32, &page.ruler));
                    assert_eq!(folds.as_ref(), Some(&anew), "seed {seed}");
                    assert!(anew.iter().all(|at| line.is_char_boundary(*at as usize)) && anew.windows(2).all(|two| two[0] < two[1]));
                }
                assert!((0..=page.most()).contains(&page.shift), "seed {seed}");
            }
            let mut picture = Picture::new(700, 500);
            let found = page.text.find("s");
            page.draw(&mut picture, &found, true, false, &Palette::of(&Default::default()));
        }
    }
}
