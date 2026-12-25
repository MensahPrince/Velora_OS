//! A terminal, as programs see it: what they write goes in, and there's a
//! screen of characters. It does what xterm does, as far as programs ask for
//! it, and calls itself `xterm-256color`.
//!
//! - this file: the screen, and what can be done to it
//! - `read`: what programs write, among it the escape sequences
//! - `keys`: what a key or the mouse sends
//! - `select`: choosing text to copy, and pasting
//! - `paint`: the screen as a picture
//!
//! The kernel's console (src/vga_buffer.rs) is a terminal too, of the kind
//! that Linux's console is.

pub mod keys;
pub mod paint;
mod read;
mod select;

use std::collections::VecDeque;

pub use select::By;

/// How many lines that left the top are kept.
const HISTORY: usize = 5000;
/// The largest it gets, each way.
const LARGEST: usize = 1000;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Colour {
    #[default]
    Default,
    /// One of the 256.
    Number(u8),
    /// 0xRRGGBB.
    Exact(u32),
}

pub const BOLD: u8 = 1;
pub const DIM: u8 = 1 << 1;
pub const UNDERLINE: u8 = 1 << 2;
pub const REVERSE: u8 = 1 << 3;
pub const HIDDEN: u8 = 1 << 4;
pub const STRUCK: u8 = 1 << 5;

/// How characters are written.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Style {
    pub letters: Colour,
    pub behind: Colour,
    pub marks: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub character: char,
    pub style: Style,
}

/// In the second cell of a character that takes two.
pub const SECOND_HALF: char = '\0';

impl Cell {
    pub const EMPTY: Cell = Cell { character: ' ', style: Style { letters: Colour::Default, behind: Colour::Default, marks: 0 } };
}

/// Those on the screen are at least as long as it's wide.
#[derive(Clone, Debug, Default)]
struct Line {
    cells: Vec<Cell>,
    /// It was too long for the screen: the next one is more of it.
    goes_on: bool,
}

impl Line {
    fn blank(width: usize, cell: Cell) -> Line {
        Line { cells: vec![cell; width], goes_on: false }
    }

    /// Make it a blank one.
    fn empty(&mut self, width: usize, cell: Cell) {
        self.cells.clear();
        self.cells.resize(width, cell);
        self.goes_on = false;
    }

    /// How many cells there are up to the last that isn't as good as nothing.
    fn used(&self) -> usize {
        self.cells.iter().rposition(|cell| *cell != Cell::EMPTY).map_or(0, |at| at + 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Shape {
    #[default]
    Block,
    Under,
    Bar,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    row: usize,
    column: usize,
    /// The last column was written: the next character goes on a new line.
    wraps: bool,
    style: Style,
    /// Whether each of the two character sets is DEC's line drawing, and
    /// which is in use.
    drawing: [bool; 2],
    set: usize,
}

/// What programs want to hear of the mouse.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Debug, Default)]
pub enum Mouse {
    #[default]
    Nothing,
    Buttons,
    /// And movements with a button down.
    Pulling,
    Everything,
}

/// What programs switch on and off.
struct Modes {
    cursor: bool,
    wrap: bool,
    /// Rows count from the top of the part that scrolls.
    origin: bool,
    insert: bool,
    /// A new line starts at the left by itself.
    new_line: bool,
    /// The arrow keys send something else.
    arrows: bool,
    focus: bool,
    mouse: Mouse,
    /// The mouse's place in decimal numbers (1006).
    mouse_numbers: bool,
    /// Marks around what's pasted (2004).
    paste: bool,
}

impl Modes {
    const START: Modes = Modes {
        cursor: true, wrap: true, origin: false, insert: false, new_line: false,
        arrows: false, focus: false, mouse: Mouse::Nothing, mouse_numbers: false, paste: false,
    };
}

pub struct Terminal {
    width: usize,
    height: usize,
    lines: VecDeque<Line>,
    history: VecDeque<Line>,
    /// How many lines were there before those.
    dropped: usize,
    chosen: Option<select::Chosen>,
    /// How many lines back is looked at.
    back: usize,
    cursor: Cursor,
    saved: Cursor,
    shape: Shape,
    /// The rows that scroll, first and last.
    part: (usize, usize),
    stops: Vec<bool>,
    modes: Modes,
    /// While a program has a screen for itself: the other one, and its cursor.
    other: Option<(VecDeque<Line>, Cursor)>,
    /// The character written last, for "again".
    last: Option<char>,
    title: Option<String>,
    copied: Option<String>,
    reader: read::Reader,
    /// What it answers.
    answers: Vec<u8>,
}

impl Terminal {
    pub fn new(width: usize, height: usize) -> Terminal {
        let (width, height) = (width.clamp(2, LARGEST), height.clamp(1, LARGEST));
        Terminal {
            width,
            height,
            lines: vec![Line::blank(width, Cell::EMPTY); height].into(),
            history: VecDeque::new(),
            dropped: 0,
            chosen: None,
            back: 0,
            cursor: Cursor::default(),
            saved: Cursor::default(),
            shape: Shape::Block,
            part: (0, height - 1),
            stops: (0..LARGEST).map(|column| column % 8 == 0).collect(),
            modes: Modes::START,
            other: None,
            last: None,
            title: None,
            copied: None,
            reader: read::Reader::default(),
            answers: Vec::new(),
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// The title that a program gave it, if there's a new one.
    pub fn take_title(&mut self) -> Option<String> {
        self.title.take()
    }

    /// What a program copied, if it did.
    pub fn take_copied(&mut self) -> Option<String> {
        self.copied.take()
    }

    /// What it has to tell the program.
    pub fn take_answers(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.answers)
    }

    fn answer(&mut self, text: &str) {
        // (Not without end, for a program that asks and doesn't listen.)
        if self.answers.len() < 4096 {
            self.answers.extend_from_slice(text.as_bytes());
        }
    }

    /// The cell that's to be seen at `row` and `column`.
    pub fn cell(&self, row: usize, column: usize) -> Cell {
        let line = if row < self.back { &self.history[self.history.len() - self.back + row] } else { &self.lines[row - self.back] };
        line.cells.get(column).copied().unwrap_or(Cell::EMPTY)
    }

    /// Where the cursor is to be seen, if it is.
    pub fn cursor(&self) -> Option<(usize, usize, Shape)> {
        let row = self.cursor.row + self.back;
        (self.modes.cursor && row < self.height).then_some((row, self.cursor.column, self.shape))
    }

    /// Look back, or forward if it's less than 0.
    pub fn look_back(&mut self, lines: isize) {
        self.back = self.back.saturating_add_signed(lines).min(self.history.len());
    }

    pub fn look_at_end(&mut self) {
        self.back = 0;
    }

    /// Whether a program has the screen for itself.
    pub fn is_other(&self) -> bool {
        self.other.is_some()
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        let (width, height) = (width.clamp(2, LARGEST), height.clamp(1, LARGEST));
        if (width, height) == (self.width, self.height) {
            return;
        }
        (self.back, self.chosen) = (0, None);
        match &mut self.other {
            // (The program that has the screen draws it anew by itself.)
            Some((lines, cursor)) => {
                wrap(lines, &mut self.history, cursor, width, height);
                cut(&mut self.lines, &mut self.cursor, width, height);
            }
            None => wrap(&mut self.lines, &mut self.history, &mut self.cursor, width, height),
        }
        self.saved.row = self.saved.row.min(height - 1);
        self.saved.column = self.saved.column.min(width - 1);
        (self.width, self.height, self.part) = (width, height, (0, height - 1));
    }

    // --------------------------------------------------------------
    // What the sequences do.
    // --------------------------------------------------------------

    /// What's left where something was erased.
    fn blank(&self) -> Cell {
        Cell { character: ' ', style: Style { behind: self.cursor.style.behind, ..Style::default() } }
    }

    fn put(&mut self, character: char) {
        let columns = columns_of(character);
        if columns == 0 || columns > self.width {
            return; // (Accents that come after their letter aren't shown.)
        }
        if self.cursor.wraps || columns == 2 && self.cursor.column + 1 == self.width {
            if self.modes.wrap {
                self.lines[self.cursor.row].goes_on = true;
                self.cursor.column = 0;
                self.line_feed();
            } else {
                self.cursor.column = self.width - columns;
            }
        }
        self.cursor.wraps = false;
        if self.modes.insert {
            self.insert_cells(columns);
        }
        let (at, style) = (self.cursor.column, self.cursor.style);
        self.split(at);
        self.split(at + columns);
        let line = &mut self.lines[self.cursor.row].cells;
        line[at] = Cell { character, style };
        if columns == 2 {
            line[at + 1] = Cell { character: SECOND_HALF, style };
        }
        self.last = Some(character);
        self.cursor.column += columns;
        if self.cursor.column >= self.width {
            self.cursor.column = self.width - 1;
            self.cursor.wraps = self.modes.wrap;
        }
    }

    /// Something is about to change on one side of `column` in the cursor's
    /// line: a character that's on both can't stay.
    fn split(&mut self, column: usize) {
        let line = &mut self.lines[self.cursor.row].cells;
        if column > 0 && line.get(column).is_some_and(|cell| cell.character == SECOND_HALF) {
            line[column - 1].character = ' ';
            line[column].character = ' ';
        }
    }

    fn line_feed(&mut self) {
        if self.cursor.row == self.part.1 {
            self.scroll_up(self.part.0, 1);
        } else if self.cursor.row + 1 < self.height {
            self.cursor.row += 1;
        }
    }

    fn line_back(&mut self) {
        if self.cursor.row == self.part.0 {
            self.scroll_down(self.part.0, 1);
        } else {
            self.cursor.row = self.cursor.row.saturating_sub(1);
        }
    }

    /// Move the lines from `top` to the end of the part that scrolls up.
    fn scroll_up(&mut self, top: usize, count: usize) {
        let bottom = self.part.1;
        let blank = self.blank();
        self.part_lines(top);
        for _ in 0..count.min(bottom + 1 - top) {
            let Some(mut line) = self.lines.remove(top) else { return };
            if top == 0 && self.other.is_none() {
                let mut kept = line.clone();
                // (One that goes on is kept whole, or its parts wouldn't fit
                // together again.)
                kept.cells.truncate(if kept.goes_on { self.width } else { kept.used() });
                kept.cells.shrink_to_fit();
                self.history.push_back(kept);
                if self.history.len() > HISTORY {
                    self.history.pop_front();
                    self.dropped += 1;
                }
                // Who looks back goes on seeing the same.
                if self.back > 0 {
                    self.back = (self.back + 1).min(self.history.len());
                }
            }
            line.empty(self.width, blank);
            self.lines.insert(bottom, line);
        }
    }

    /// Lines from `top` on are about to move: those that stay aren't followed
    /// by what they went on with any more.
    fn part_lines(&mut self, top: usize) {
        for row in [top.checked_sub(1), (self.part.1 + 1 < self.height).then_some(self.part.1)].into_iter().flatten() {
            self.lines[row].goes_on = false;
        }
    }

    fn scroll_down(&mut self, top: usize, count: usize) {
        let bottom = self.part.1;
        let blank = self.blank();
        self.part_lines(top);
        for _ in 0..count.min(bottom + 1 - top) {
            let Some(mut line) = self.lines.remove(bottom) else { return };
            line.empty(self.width, blank);
            self.lines.insert(top, line);
        }
    }

    /// Erase from one column up to another in `row`.
    fn erase(&mut self, row: usize, from: usize, to: usize) {
        let blank = self.blank();
        if row == self.cursor.row {
            self.split(from);
            self.split(to);
        }
        let line = &mut self.lines[row];
        if to >= self.width {
            line.goes_on = false;
        }
        let to = if to >= self.width { line.cells.len() } else { to };
        line.cells[from.min(to)..to].fill(blank);
    }

    fn insert_cells(&mut self, count: usize) {
        let (at, blank, width) = (self.cursor.column, self.blank(), self.width);
        let count = count.min(width - at);
        self.split(at);
        self.split(width - count);
        let line = &mut self.lines[self.cursor.row].cells[at..width];
        line.rotate_right(count);
        line[..count].fill(blank);
    }

    fn delete_cells(&mut self, count: usize) {
        let (at, blank, width) = (self.cursor.column, self.blank(), self.width);
        let count = count.min(width - at);
        self.split(at);
        self.split(at + count);
        let line = &mut self.lines[self.cursor.row].cells[at..width];
        line.rotate_left(count);
        let kept = line.len() - count;
        line[kept..].fill(blank);
    }

    /// Go to a row and a column, from 0. `row` may count from the top of the
    /// part that scrolls.
    fn go(&mut self, row: usize, column: usize) {
        let (top, bottom) = if self.modes.origin { self.part } else { (0, self.height - 1) };
        self.cursor.row = (top + row).min(bottom);
        self.cursor.column = column.min(self.width - 1);
        self.cursor.wraps = false;
    }

    /// Give a program a screen for itself, or take it away again.
    fn set_other(&mut self, on: bool) {
        if on && self.other.is_none() {
            let blank = vec![Line::blank(self.width, self.blank()); self.height].into();
            self.other = Some((std::mem::replace(&mut self.lines, blank), self.cursor));
            self.back = 0;
        } else if !on && let Some((lines, cursor)) = self.other.take() {
            self.lines = lines;
            self.cursor = cursor;
        }
    }

    fn reset(&mut self) {
        let history = std::mem::take(&mut self.history);
        let answers = std::mem::take(&mut self.answers);
        *self = Terminal { history, answers, ..Terminal::new(self.width, self.height) };
    }
}

/// Lines of another width and number, as they are: for a program that has the
/// screen for itself.
fn cut(lines: &mut VecDeque<Line>, cursor: &mut Cursor, width: usize, height: usize) {
    while lines.len() > height {
        // What's below the cursor goes first.
        if cursor.row + 1 < lines.len() {
            lines.pop_back();
        } else {
            lines.pop_front();
            cursor.row = cursor.row.saturating_sub(1);
        }
    }
    lines.resize(height, Line::default());
    for line in lines.iter_mut().filter(|line| line.cells.len() < width) {
        line.cells.resize(width, Cell::EMPTY);
    }
    (cursor.column, cursor.wraps) = (cursor.column.min(width - 1), false);
}

/// Wrap everything anew for another width, as Linux's terminals do: what was
/// one line stays one. The cursor stays on its character.
fn wrap(lines: &mut VecDeque<Line>, history: &mut VecDeque<Line>, cursor: &mut Cursor, width: usize, height: usize) {
    let first = history.len();
    let at = first + cursor.row;
    // Blank lines at the end are no text, but room for it. If there's none,
    // the end of the text stays at the bottom; else the beginning at the top.
    let end = (0..lines.len()).rfind(|&row| lines[row].used() > 0).unwrap_or(0).max(cursor.row);
    let full = end + 1 == lines.len();
    lines.truncate(end + 1);
    let mut all = std::mem::take(history);
    all.append(lines);

    let mut wrapped: VecDeque<Line> = VecDeque::with_capacity(all.len());
    // Where the cursor and the top of the screen come to be.
    let (mut place, mut top) = ((0, 0), 0);
    let mut whole: Vec<Cell> = Vec::new();
    let (mut cursor_at, mut top_at) = (None, None);
    let count = all.len();
    for (index, mut line) in all.into_iter().enumerate() {
        if index == first {
            top_at = Some(whole.len());
        }
        if index == at {
            cursor_at = Some(whole.len() + cursor.column + cursor.wraps as usize);
        }
        let goes_on = line.goes_on && index + 1 < count;
        if goes_on {
            // (A character of two cells that didn't fit has left one free.)
            whole.append(&mut line.cells);
            continue;
        }
        // Behind the text there may be colour, which is kept if it fits.
        let used = line.used();
        let text = line.cells.iter().rposition(|cell| cell.character != ' ').map_or(0, |at| at + 1);
        line.cells.truncate(if whole.len() + used <= width { used } else { text });
        whole.append(&mut line.cells);
        if let Some(cursor_at) = cursor_at {
            whole.resize(whole.len().max(cursor_at), Cell::EMPTY);
        }
        // Cut it into pieces.
        let mut from = 0;
        loop {
            let mut to = (from + width).min(whole.len());
            if to < whole.len() && whole[to].character == SECOND_HALF && to > from + 1 {
                to -= 1;
            }
            let last = to == whole.len();
            let row = wrapped.len();
            if let Some(at) = cursor_at.filter(|at| *at >= from && (*at < to || last)) {
                place = (row, at - from);
            }
            if top_at.is_some_and(|at| at >= from && (at < to || last)) {
                top = row;
            }
            wrapped.push_back(Line { cells: whole[from..to].to_vec(), goes_on: !last });
            if last {
                // Right behind a full row it's at the start of the next, as
                // it would be had it been moved there.
                if cursor_at == Some(to) && to - from == width && !cursor.wraps {
                    wrapped[row].goes_on = true;
                    wrapped.push_back(Line::default());
                    place = (row + 1, 0);
                }
                break;
            }
            from = to;
        }
        whole.clear();
        (cursor_at, top_at) = (None, None);
    }

    let lowest = wrapped.len().saturating_sub(height);
    let top = if full { lowest } else { top.max(lowest) }.min(place.0);
    *lines = wrapped.split_off(top);
    lines.resize(height, Line::default());
    for line in lines.iter_mut() {
        line.cells.resize(width, Cell::EMPTY);
    }
    if wrapped.len() > HISTORY {
        wrapped.drain(..wrapped.len() - HISTORY);
    }
    *history = wrapped;
    cursor.row = place.0 - top;
    (cursor.column, cursor.wraps) = (place.1.min(width - 1), place.1 >= width);
}

/// How many cells a character takes: two for those of East Asia and for
/// pictures, none for what goes on top of the one before.
fn columns_of(character: char) -> usize {
    match character as u32 {
        ..0x300 => 1,
        0x300..=0x36F | 0x483..=0x489 | 0x591..=0x5BD | 0x610..=0x61A | 0x64B..=0x65F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x20D0..=0x20F0 | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0xFEFF
        | 0xE0000..=0xE01EF => 0,
        0x1100..=0x115F | 0x231A..=0x231B | 0x2329..=0x232A | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 | 0x25FD..=0x25FE
        | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1 | 0x26AA..=0x26AB | 0x26BD..=0x26BE | 0x26C4..=0x26C5
        | 0x26CE | 0x26D4 | 0x26EA | 0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B | 0x2728 | 0x274C
        | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0 | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55
        | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0xA4CF | 0xA960..=0xA97C | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF01..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F004 | 0x1F0CF | 0x1F18E
        | 0x1F191..=0x1F19A | 0x1F200..=0x1F320 | 0x1F32D..=0x1F335 | 0x1F337..=0x1F37C | 0x1F37E..=0x1F393
        | 0x1F3A0..=0x1F3CA | 0x1F3CF..=0x1F3D3 | 0x1F3E0..=0x1F3F0 | 0x1F3F4 | 0x1F3F8..=0x1F43E | 0x1F440
        | 0x1F442..=0x1F4FC | 0x1F4FF..=0x1F53D | 0x1F54B..=0x1F54E | 0x1F550..=0x1F567 | 0x1F57A | 0x1F595..=0x1F596
        | 0x1F5A4 | 0x1F5FB..=0x1F64F | 0x1F680..=0x1F6C5 | 0x1F6CC | 0x1F6D0..=0x1F6D2 | 0x1F6D5..=0x1F6D7
        | 0x1F6DC..=0x1F6DF | 0x1F6EB..=0x1F6EC | 0x1F6F4..=0x1F6FC | 0x1F7E0..=0x1F7EB | 0x1F90C..=0x1F93A
        | 0x1F93C..=0x1F945 | 0x1F947..=0x1F9FF | 0x1FA70..=0x1FAFF | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(terminal: &Terminal) -> String {
        let (width, height) = terminal.size();
        let rows: Vec<String> = (0..height).map(|row| (0..width).map(|column| terminal.cell(row, column).character).filter(|one| *one != SECOND_HALF).collect::<String>().trim_end().to_string()).collect();
        rows.join("|").trim_end_matches('|').to_string()
    }

    fn place(terminal: &Terminal) -> (usize, usize) {
        terminal.cursor().map(|(row, column, _)| (row, column)).unwrap()
    }

    #[test]
    fn wraps_anew() {
        let mut terminal = Terminal::new(10, 5);
        terminal.write(b"one\r\n0123456789abcdefghijKLM\r\n~ # ab");
        assert_eq!(text(&terminal), "one|0123456789|abcdefghij|KLM|~ # ab");
        terminal.resize(8, 5);
        assert_eq!(text(&terminal), "01234567|89abcdef|ghijKLM|~ # ab".replacen("01234567", "one|01234567", 1));
        assert_eq!(place(&terminal), (4, 6));
        terminal.resize(30, 5);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("one|0123456789abcdefghijKLM|~ # ab", (2, 6)));
        // Narrow: the first ones leave, and come back.
        terminal.resize(4, 5);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("cdef|ghij|KLM|~ #|ab", (4, 2)));
        terminal.resize(10, 5);
        assert_eq!(text(&terminal), "one|0123456789|abcdefghij|KLM|~ # ab");
    }

    #[test]
    fn at_the_very_edge() {
        let mut terminal = Terminal::new(10, 5);
        terminal.write(b"top\r\n0123456789ab");
        terminal.resize(6, 5);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("top|012345|6789ab", (3, 0)));
        terminal.resize(12, 5);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("top|0123456789ab", (2, 0)));
        terminal.resize(20, 5);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("top|0123456789ab", (1, 12)));
    }

    #[test]
    fn clear_is_for_good() {
        let mut terminal = Terminal::new(20, 4);
        (0..30).for_each(|number| terminal.write(format!("{number}\r\n").as_bytes()));
        // Only the screen: the rest isn't pulled down again by a taller one.
        terminal.write(b"\x1b[H\x1b[J~ # ");
        terminal.resize(20, 8);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("~ #", (0, 4)));
        terminal.look_back(1);
        assert_eq!(terminal.cell(0, 0).character, '2');
        terminal.write(b"\x1b[H\x1b[2J\x1b[3J~ # ");
        terminal.look_back(5);
        assert_eq!((text(&terminal).as_str(), terminal.back), ("~ #", 0));
    }

    #[test]
    fn a_taller_one_shows_more_and_a_lower_one_the_end() {
        let mut terminal = Terminal::new(20, 3);
        terminal.write(b"1\r\n2\r\n3\r\n4\r\n5");
        terminal.resize(20, 5);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("1|2|3|4|5", (4, 1)));
        terminal.resize(20, 2);
        assert_eq!((text(&terminal).as_str(), place(&terminal)), ("4|5", (1, 1)));
    }

    #[test]
    fn wide_characters_stay_whole() {
        let mut terminal = Terminal::new(6, 4);
        terminal.write("漢字漢字漢字".as_bytes());
        for (width, wanted) in [(5, "漢字|漢字|漢字"), (4, "漢字|漢字|漢字"), (12, "漢字漢字漢字"), (3, "漢|字|漢|字")] {
            let mut terminal = Terminal::new(6, 4);
            terminal.write("漢字漢字漢字".as_bytes());
            terminal.resize(width, 4);
            let text = text(&terminal);
            assert!(if width == 3 { text == "漢|字|漢|字" } else { text == wanted }, "{width}: {text}");
        }
        terminal.write(b"!");
    }

    /// Whatever is written and however it's pulled about, nothing breaks, and
    /// the text on it stays the same.
    #[test]
    fn anything_goes() {
        let mut number = 7u32;
        let mut random = |most: usize| {
            number = number.wrapping_mul(1664525).wrapping_add(1013904223);
            (number >> 8) as usize % most
        };
        for round in 0..300 {
            let mut terminal = Terminal::new(2 + random(40), 1 + random(12));
            for _ in 0..60 {
                match random(9) {
                    0 => terminal.write("漢字".as_bytes()),
                    1 => terminal.write(format!("\x1b[{};{}H", random(14), random(44)).as_bytes()),
                    2 => terminal.write(format!("\x1b[{}{}", random(4), ["J", "K", "L", "M", "P", "@", "S", "T"][random(8)]).as_bytes()),
                    3 => terminal.write(format!("\x1b[{};{}r", random(6), random(12)).as_bytes()),
                    4 => terminal.write([&b"\x1b[?1049h"[..], b"\x1b[?1049l", b"\x1b[44m", b"\x1b[m", b"\x1b[?7l", b"\x1b[?7h"][random(6)]),
                    5 => terminal.write(b"\r\n"),
                    6 | 7 => terminal.resize(1 + random(50), random(14)),
                    _ => terminal.write(&vec![b'a' + round as u8 % 26; random(70)]),
                }
                let (width, height) = terminal.size();
                assert_eq!(terminal.lines.len(), height);
                assert!(terminal.lines.iter().all(|line| line.cells.len() >= width));
                assert!(terminal.cursor.row < height && terminal.cursor.column < width);
                if terminal.other.is_none() && random(4) == 0 {
                    let all = |terminal: &Terminal| terminal.history.iter().chain(&terminal.lines).flat_map(|line| &line.cells).map(|cell| cell.character).filter(|one| !" \0".contains(*one)).collect::<String>();
                    let before = all(&terminal);
                    // (What's behind the cursor may be pushed out below.)
                    let (row, column) = (terminal.cursor.row, terminal.cursor.column);
                    let below = terminal.lines.iter().skip(row + 1).any(|line| line.used() > 0) || terminal.lines[row].used() > column + 1;
                    terminal.resize(2 + random(50), height);
                    if !below {
                        assert_eq!(all(&terminal), before);
                    }
                }
            }
        }
    }
}
