//! A terminal, as programs see it: what they write goes in, and there's a
//! screen of characters. It does what xterm does, as far as programs ask for
//! it, and calls itself `xterm-256color`.
//!
//! - this file: the screen, and what can be done to it
//! - `read`: what programs write, among it the escape sequences
//! - `keys`: what a key or the mouse sends
//! - `paint`: the screen as a picture
//!
//! The kernel's console (src/vga_buffer.rs) is a terminal too, of the kind
//! that Linux's console is.

pub mod keys;
pub mod paint;
mod read;

use std::collections::VecDeque;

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

/// It may be longer than the screen is wide: what doesn't fit after the
/// window got narrower is still there when it's wide again.
type Line = Vec<Cell>;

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
}

impl Modes {
    const START: Modes = Modes {
        cursor: true, wrap: true, origin: false, insert: false, new_line: false,
        arrows: false, focus: false, mouse: Mouse::Nothing, mouse_numbers: false,
    };
}

pub struct Terminal {
    width: usize,
    height: usize,
    lines: VecDeque<Line>,
    history: VecDeque<Line>,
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
            lines: vec![vec![Cell::EMPTY; width]; height].into(),
            history: VecDeque::new(),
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
        line.get(column).copied().unwrap_or(Cell::EMPTY)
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
        self.back = 0;
        let fit = |lines: &mut VecDeque<Line>, cursor: &mut Cursor, history: Option<&mut VecDeque<Line>>| {
            let mut unused = VecDeque::new();
            let history = history.unwrap_or(&mut unused);
            while lines.len() > height {
                // What's below the cursor goes first, then the oldest.
                if cursor.row + 1 < lines.len() {
                    lines.pop_back();
                } else {
                    history.extend(lines.pop_front());
                    cursor.row = cursor.row.saturating_sub(1);
                }
            }
            while lines.len() < height {
                match history.pop_back() {
                    Some(line) => {
                        lines.push_front(line);
                        cursor.row += 1;
                    }
                    None => lines.push_back(Vec::new()),
                }
            }
            for line in lines.iter_mut().filter(|line| line.len() < width) {
                line.resize(width, Cell::EMPTY);
            }
            cursor.column = cursor.column.min(width - 1);
            cursor.wraps = false;
        };
        match &mut self.other {
            Some((lines, cursor)) => {
                fit(lines, cursor, Some(&mut self.history));
                fit(&mut self.lines, &mut self.cursor, None);
            }
            None => fit(&mut self.lines, &mut self.cursor, Some(&mut self.history)),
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
        let line = &mut self.lines[self.cursor.row];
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
        let line = &mut self.lines[self.cursor.row];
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
        for _ in 0..count.min(bottom + 1 - top) {
            let Some(mut line) = self.lines.remove(top) else { return };
            if top == 0 && self.other.is_none() {
                let mut kept = line.clone();
                let used = kept.iter().rposition(|cell| *cell != Cell::EMPTY).map_or(0, |at| at + 1);
                kept.truncate(used);
                kept.shrink_to_fit();
                self.history.push_back(kept);
                if self.history.len() > HISTORY {
                    self.history.pop_front();
                }
                // Who looks back goes on seeing the same.
                if self.back > 0 {
                    self.back = (self.back + 1).min(self.history.len());
                }
            }
            line.clear();
            line.resize(self.width, blank);
            self.lines.insert(bottom, line);
        }
    }

    fn scroll_down(&mut self, top: usize, count: usize) {
        let bottom = self.part.1;
        let blank = self.blank();
        for _ in 0..count.min(bottom + 1 - top) {
            let Some(mut line) = self.lines.remove(bottom) else { return };
            line.clear();
            line.resize(self.width, blank);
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
        // (With what's out of sight on the right.)
        let to = if to >= self.width { line.len() } else { to };
        line[from.min(to)..to].fill(blank);
    }

    fn insert_cells(&mut self, count: usize) {
        let (at, blank, width) = (self.cursor.column, self.blank(), self.width);
        let count = count.min(width - at);
        self.split(at);
        self.split(width - count);
        let line = &mut self.lines[self.cursor.row][at..width];
        line.rotate_right(count);
        line[..count].fill(blank);
    }

    fn delete_cells(&mut self, count: usize) {
        let (at, blank, width) = (self.cursor.column, self.blank(), self.width);
        let count = count.min(width - at);
        self.split(at);
        self.split(at + count);
        let line = &mut self.lines[self.cursor.row][at..width];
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
            let blank = vec![vec![self.blank(); self.width]; self.height].into();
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
