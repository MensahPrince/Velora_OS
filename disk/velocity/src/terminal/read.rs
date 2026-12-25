//! What programs write to a terminal: characters in UTF-8, control
//! characters, and escape sequences.

use super::{BOLD, Colour, DIM, HIDDEN, Mouse, REVERSE, STRUCK, Shape, Style, Terminal, UNDERLINE};

/// The most numbers a sequence has, and the longest text.
const MOST_NUMBERS: usize = 32;
const LONGEST: usize = 2048;
/// But a program may copy more.
const COPY: &[u8] = b"52;";
const LONGEST_COPY: usize = 1 << 20;

#[derive(Default)]
pub struct Reader {
    state: State,
    /// A character so far, how many bytes are to come, and the least that so
    /// long a one may be.
    code: u32,
    needed: u8,
    least: u32,
    /// A sequence's numbers. Those after a ':' belong to the one before.
    numbers: Vec<Number>,
    /// `?`, `>` and the like at its beginning, or 0; and one like `$`, or a
    /// space, before its end.
    kind: u8,
    middle: u8,
    text: Vec<u8>,
}

#[derive(Clone, Copy, Default)]
struct Number {
    value: u16,
    given: bool,
    belongs: bool,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum State {
    #[default]
    Ground,
    Escape,
    /// ESC [
    Sequence,
    /// One that can't be right, up to its end.
    Ignored,
    /// ESC ( or ESC ): which set.
    Set(usize),
    /// ESC # and others: one more.
    Skip,
    /// ESC ]: text for the terminal; and the ESC that may end it.
    Text,
    /// ESC P and others: text for nobody.
    Lost,
}

/// DEC's line drawing: what 0x60 to 0x7E show as.
const DRAWING: [char; 31] = [
    '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻', '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π',
    '≠', '£', '·',
];

impl Terminal {
    /// A program wrote this.
    pub fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|&byte| self.byte(byte));
        self.check_chosen();
    }

    fn byte(&mut self, byte: u8) {
        const WRONG: char = '\u{FFFD}';
        if matches!(self.reader.state, State::Text | State::Lost) {
            return self.text_byte(byte);
        }
        if self.reader.needed > 0 {
            if byte & 0xC0 == 0x80 {
                self.reader.code = self.reader.code << 6 | (byte & 0x3F) as u32;
                self.reader.needed -= 1;
                if self.reader.needed == 0 {
                    let whole = char::from_u32(self.reader.code).filter(|character| *character as u32 >= self.reader.least);
                    self.put(whole.unwrap_or(WRONG));
                }
                return;
            }
            // Cut short.
            self.reader.needed = 0;
            self.put(WRONG);
        }
        match byte {
            0x1B => self.reader.state = State::Escape,
            ..0x20 | 0x7F => self.control(byte),
            0x20..0x7F => self.letter(byte),
            _ if self.reader.state != State::Ground => self.reader.state = State::Ground,
            0xC2..0xF5 => {
                let (needed, bits, least) = match byte {
                    ..0xE0 => (1, byte & 0x1F, 0x80),
                    ..0xF0 => (2, byte & 0xF, 0x800),
                    _ => (3, byte & 7, 0x1_0000),
                };
                (self.reader.needed, self.reader.code, self.reader.least) = (needed, bits as u32, least);
            }
            _ => self.put(WRONG),
        }
    }

    /// (These do the same in the middle of a sequence.)
    fn control(&mut self, byte: u8) {
        const CANCEL: u8 = 0x18;
        const SUBSTITUTE: u8 = 0x1A;
        match byte {
            CANCEL | SUBSTITUTE => self.reader.state = State::Ground,
            8 => {
                self.cursor.column = self.cursor.column.saturating_sub(1);
                self.cursor.wraps = false;
            }
            b'\t' => self.tab(1),
            b'\n' | 11 | 12 => {
                if self.modes.new_line {
                    self.cursor.column = 0;
                }
                self.cursor.wraps = false;
                self.line_feed();
            }
            b'\r' => (self.cursor.column, self.cursor.wraps) = (0, false),
            14 => self.cursor.set = 1,
            15 => self.cursor.set = 0,
            _ => {}
        }
    }

    fn tab(&mut self, count: usize) {
        for _ in 0..count.min(self.width) {
            let next = (self.cursor.column + 1..self.width).find(|&column| self.stops[column]);
            self.cursor.column = next.unwrap_or(self.width - 1);
        }
    }

    fn letter(&mut self, byte: u8) {
        match self.reader.state {
            State::Ground => {
                let drawing = self.cursor.drawing[self.cursor.set];
                self.put(match byte {
                    b'_' if drawing => ' ',
                    0x60..=0x7E if drawing => DRAWING[byte as usize - 0x60],
                    _ => byte as char,
                });
            }
            State::Escape => self.escape(byte),
            State::Set(which) => {
                self.cursor.drawing[which] = byte == b'0';
                self.reader.state = State::Ground;
            }
            State::Skip => self.reader.state = State::Ground,
            State::Ignored => {
                if byte >= 0x40 {
                    self.reader.state = State::Ground;
                }
            }
            State::Sequence => self.sequence_byte(byte),
            State::Text | State::Lost => {}
        }
    }

    fn escape(&mut self, byte: u8) {
        self.reader.state = State::Ground;
        match byte {
            b'[' => {
                self.reader.numbers.clear();
                (self.reader.kind, self.reader.middle) = (0, 0);
                self.reader.state = State::Sequence;
            }
            b']' => {
                self.reader.text.clear();
                self.reader.state = State::Text;
            }
            b'P' | b'X' | b'^' | b'_' => self.reader.state = State::Lost,
            b'(' => self.reader.state = State::Set(0),
            b')' => self.reader.state = State::Set(1),
            b' ' | b'#' | b'%' | b'*' | b'+' | b'-' | b'.' | b'/' => self.reader.state = State::Skip,
            b'7' => self.saved = self.cursor,
            b'8' => self.cursor = self.saved,
            b'D' => self.line_feed(),
            b'E' => {
                self.cursor.column = 0;
                self.line_feed();
            }
            b'H' => self.stops[self.cursor.column] = true,
            b'M' => self.line_back(),
            b'c' => self.reset(),
            _ => {}
        }
        if matches!(byte, b'D' | b'E' | b'M') {
            self.cursor.wraps = false;
        }
    }

    fn text_byte(&mut self, byte: u8) {
        const BELL: u8 = 7;
        match byte {
            BELL | 0x18 | 0x1A | 0x1B => {
                // (A backslash follows the ESC, which then does nothing.)
                let state = std::mem::replace(&mut self.reader.state, if byte == 0x1B { State::Escape } else { State::Ground });
                if state == State::Text && matches!(byte, BELL | 0x1B) {
                    self.text_ends(if byte == BELL { "\x07" } else { "\x1b\\" });
                }
            }
            _ if self.reader.state == State::Text && self.reader.text.len() < if self.reader.text.starts_with(COPY) { LONGEST_COPY } else { LONGEST } => {
                self.reader.text.push(byte);
            }
            _ => {}
        }
    }

    fn text_ends(&mut self, end: &str) {
        let text = String::from_utf8_lossy(&std::mem::take(&mut self.reader.text)).into_owned();
        let Some((number, text)) = text.split_once(';') else { return };
        match number {
            // (Nobody is told what others copied. And half of it is nothing.)
            "52" if text.len() + COPY.len() < LONGEST_COPY => {
                let bytes = text.split_once(';').and_then(|(_, text)| super::select::from_base64(text));
                self.copied = bytes.filter(|bytes| !bytes.is_empty()).map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            }
            "0" | "2" => self.title = Some(text.to_string()),
            // The colours of the letters and behind them, which programs ask
            // for to see if it's dark.
            "10" | "11" if text == "?" => {
                let [_, red, green, blue] = if number == "10" { super::paint::LETTERS } else { super::paint::BEHIND }.to_be_bytes();
                self.answer(&format!("\x1b]{number};rgb:{red:02x}{red:02x}/{green:02x}{green:02x}/{blue:02x}{blue:02x}{end}"));
            }
            _ => {}
        }
    }

    fn sequence_byte(&mut self, byte: u8) {
        let reader = &mut self.reader;
        match byte {
            b'0'..=b'9' if reader.middle == 0 => {
                if reader.numbers.is_empty() {
                    reader.numbers.push(Number::default());
                }
                if let Some(number) = reader.numbers.last_mut() {
                    number.given = true;
                    number.value = number.value.saturating_mul(10).saturating_add((byte - b'0') as u16);
                }
            }
            b';' | b':' if reader.middle == 0 => {
                if reader.numbers.is_empty() {
                    reader.numbers.push(Number::default());
                }
                if reader.numbers.len() == MOST_NUMBERS {
                    reader.state = State::Ignored;
                } else {
                    reader.numbers.push(Number { belongs: byte == b':', ..Number::default() });
                }
            }
            b'<'..=b'?' if reader.numbers.is_empty() && reader.kind == 0 => reader.kind = byte,
            0x20..=0x2F => reader.middle = byte,
            0x30..=0x3F => reader.state = State::Ignored,
            _ => {
                reader.state = State::Ground;
                self.sequence(byte);
            }
        }
    }

    /// Number `index`; if it's not there, or 0, it's `usual`.
    fn number(&self, index: usize, usual: usize) -> usize {
        self.reader.numbers.get(index).map(|number| number.value as usize).filter(|value| *value != 0).unwrap_or(usual)
    }

    fn sequence(&mut self, end: u8) {
        let first = self.number(0, 0);
        match (self.reader.kind, self.reader.middle, end) {
            (0, 0, _) => self.usual_sequence(end),
            (b'?', 0, b'h' | b'l') => {
                for number in std::mem::take(&mut self.reader.numbers) {
                    self.set_mode(number.value, end == b'h');
                }
            }
            // "Which are you?" Something like a VT220, from Velora.
            (b'>', 0, b'c') => self.answer("\x1b[>1;10;0c"),
            (b'?', 0, b'n') if first == 6 => self.tell_place("?"),
            // "Do you know this mode?"
            (b'?', b'$', b'p') => {
                let state = match first {
                    1 => Some(self.modes.arrows),
                    6 => Some(self.modes.origin),
                    7 => Some(self.modes.wrap),
                    25 => Some(self.modes.cursor),
                    1000 => Some(self.modes.mouse == Mouse::Buttons),
                    1002 => Some(self.modes.mouse == Mouse::Pulling),
                    1003 => Some(self.modes.mouse == Mouse::Everything),
                    1004 => Some(self.modes.focus),
                    1006 => Some(self.modes.mouse_numbers),
                    1049 => Some(self.other.is_some()),
                    _ => None,
                };
                self.answer(&format!("\x1b[?{first};{}$y", match state { Some(true) => 1, Some(false) => 2, None => 0 }));
            }
            (0, b' ', b'q') => {
                self.shape = match first {
                    3 | 4 => Shape::Under,
                    5 | 6 => Shape::Bar,
                    _ => Shape::Block,
                }
            }
            (0, b'!', b'p') => {
                self.modes = super::Modes { mouse: self.modes.mouse, mouse_numbers: self.modes.mouse_numbers, focus: self.modes.focus, ..super::Modes::START };
                self.part = (0, self.height - 1);
                self.cursor = super::Cursor { row: self.cursor.row, column: self.cursor.column, ..super::Cursor::default() };
                self.saved = super::Cursor::default();
            }
            _ => {}
        }
    }

    fn tell_place(&mut self, kind: &str) {
        let top = if self.modes.origin { self.part.0 } else { 0 };
        self.answer(&format!("\x1b[{kind}{};{}R", self.cursor.row.saturating_sub(top) + 1, self.cursor.column + 1));
    }

    fn usual_sequence(&mut self, end: u8) {
        let first = self.number(0, 0);
        let count = self.number(0, 1);
        let (row, column) = (self.cursor.row, self.cursor.column);
        let (top, bottom) = self.part;
        // Going up and down stops at the edge of the part that scrolls, for
        // who is in it.
        let up = |count: usize| row.saturating_sub(count).max(if row >= top { top } else { 0 });
        let down = |count: usize| (row + count).min(if row <= bottom { bottom } else { self.height - 1 });
        match end {
            b'A' => self.cursor.row = up(count),
            b'B' | b'e' => self.cursor.row = down(count),
            b'C' | b'a' => self.cursor.column = (column + count).min(self.width - 1),
            b'D' => self.cursor.column = column.saturating_sub(count),
            b'E' => (self.cursor.row, self.cursor.column) = (down(count), 0),
            b'F' => (self.cursor.row, self.cursor.column) = (up(count), 0),
            b'G' | b'`' => self.cursor.column = (count - 1).min(self.width - 1),
            b'd' => self.go(count - 1, column),
            b'H' | b'f' => self.go(count - 1, self.number(1, 1) - 1),
            b'I' => self.tab(count),
            b'Z' => {
                for _ in 0..count.min(self.width) {
                    self.cursor.column = (0..self.cursor.column).rev().find(|&column| self.stops[column]).unwrap_or(0);
                }
            }
            b'J' => {
                match first {
                    0 => {
                        self.erase(row, column, self.width);
                        (row + 1..self.height).for_each(|row| self.erase(row, 0, self.width));
                    }
                    1 => {
                        (0..row).for_each(|row| self.erase(row, 0, self.width));
                        self.erase(row, 0, column + 1);
                    }
                    2 => (0..self.height).for_each(|row| self.erase(row, 0, self.width)),
                    3 => {
                        self.dropped += self.history.len();
                        self.history.clear();
                        self.back = 0;
                    }
                    _ => {}
                }
                return;
            }
            b'K' => {
                match first {
                    0 => self.erase(row, column, self.width),
                    1 => self.erase(row, 0, column + 1),
                    2 => self.erase(row, 0, self.width),
                    _ => {}
                }
                return;
            }
            b'X' => return self.erase(row, column, (column + count).min(self.width)),
            b'@' => self.insert_cells(count),
            b'P' => self.delete_cells(count),
            b'L' | b'M' if (top..=bottom).contains(&row) => {
                if end == b'L' { self.scroll_down(row, count) } else { self.delete_lines(row, count) }
                self.cursor.column = 0;
            }
            b'S' => return self.scroll_up(top, count),
            b'T' if self.reader.numbers.len() < 2 => return self.scroll_down(top, count),
            b'b' => {
                if let Some(last) = self.last {
                    (0..count.min(self.width * self.height)).for_each(|_| self.put(last));
                }
                return;
            }
            b'r' => {
                let bottom = self.number(1, self.height).min(self.height) - 1;
                if count - 1 < bottom {
                    self.part = (count - 1, bottom);
                    self.go(0, 0);
                }
            }
            b's' => self.saved = self.cursor,
            b'u' => return self.cursor = self.saved,
            b'g' => match first {
                0 => self.stops[column] = false,
                3 => self.stops.fill(false),
                _ => {}
            },
            b'h' | b'l' => {
                for number in std::mem::take(&mut self.reader.numbers) {
                    match number.value {
                        4 => self.modes.insert = end == b'h',
                        20 => self.modes.new_line = end == b'h',
                        _ => {}
                    }
                }
                return;
            }
            b'n' => match first {
                5 => return self.answer("\x1b[0n"),
                6 => return self.tell_place(""),
                _ => return,
            },
            b'c' if first == 0 => return self.answer("\x1b[?62;22c"),
            // How large it is, in characters.
            b't' if first == 18 => return self.answer(&format!("\x1b[8;{};{}t", self.height, self.width)),
            b'm' => return self.set_style(),
            _ => return,
        }
        self.cursor.wraps = false;
    }

    /// As `scroll_up`, but nobody will look back for these.
    fn delete_lines(&mut self, top: usize, count: usize) {
        let blank = self.blank();
        self.part_lines(top);
        for _ in 0..count.min(self.part.1 + 1 - top) {
            if let Some(mut line) = self.lines.remove(top) {
                line.empty(self.width, blank);
                self.lines.insert(self.part.1, line);
            }
        }
    }

    fn set_mode(&mut self, mode: u16, on: bool) {
        let mouse = |kind: Mouse| if on { kind } else { Mouse::Nothing };
        match mode {
            1 => self.modes.arrows = on,
            6 => {
                self.modes.origin = on;
                self.go(0, 0);
            }
            7 => {
                self.modes.wrap = on;
                self.cursor.wraps &= on;
            }
            25 => self.modes.cursor = on,
            47 | 1047 => {
                // (It keeps the cursor where it is.)
                let cursor = self.cursor;
                self.set_other(on);
                self.cursor = cursor;
            }
            1048 => if on { self.saved = self.cursor } else { self.cursor = self.saved },
            1049 => self.set_other(on),
            1000 => self.modes.mouse = mouse(Mouse::Buttons),
            1002 => self.modes.mouse = mouse(Mouse::Pulling),
            1003 => self.modes.mouse = mouse(Mouse::Everything),
            1004 => self.modes.focus = on,
            1006 => self.modes.mouse_numbers = on,
            2004 => self.modes.paste = on,
            _ => {}
        }
    }

    fn set_style(&mut self) {
        let mut numbers = std::mem::take(&mut self.reader.numbers);
        if numbers.is_empty() {
            numbers.push(Number::default());
        }
        let style = &mut self.cursor.style;
        let mut at = 0;
        while at < numbers.len() {
            let value = numbers[at].value;
            at += 1;
            // Those that belong to it, with colons.
            let own = numbers[at..].iter().take_while(|number| number.belongs).count();
            let parts = &numbers[at..at + own];
            at += own;
            match value {
                0 => *style = Style::default(),
                1 => style.marks |= BOLD,
                2 => style.marks |= DIM,
                4 if parts.first().is_some_and(|kind| kind.value == 0) => style.marks &= !UNDERLINE,
                4 | 21 => style.marks |= UNDERLINE,
                7 => style.marks |= REVERSE,
                8 => style.marks |= HIDDEN,
                9 => style.marks |= STRUCK,
                22 => style.marks &= !(BOLD | DIM),
                24 => style.marks &= !UNDERLINE,
                27 => style.marks &= !REVERSE,
                28 => style.marks &= !HIDDEN,
                29 => style.marks &= !STRUCK,
                30..=37 => style.letters = Colour::Number(value as u8 - 30),
                39 => style.letters = Colour::Default,
                40..=47 => style.behind = Colour::Number(value as u8 - 40),
                49 => style.behind = Colour::Default,
                90..=97 => style.letters = Colour::Number(value as u8 - 90 + 8),
                100..=107 => style.behind = Colour::Number(value as u8 - 100 + 8),
                38 | 48 | 58 => {
                    let rest = if own > 0 { parts } else { &numbers[at..] };
                    let (colour, used) = colour(rest, own > 0);
                    if own == 0 {
                        at += used;
                    }
                    match (value, colour) {
                        (38, Some(colour)) => style.letters = colour,
                        (48, Some(colour)) => style.behind = colour,
                        _ => {} // (58 is the line under them.)
                    }
                }
                _ => {}
            }
        }
    }
}

/// `5;N` or `2;R;G;B`, and how many numbers that took. With colons there may
/// be one more after the 2, which says nothing here.
fn colour(numbers: &[Number], colons: bool) -> (Option<Colour>, usize) {
    match numbers {
        [kind, number, ..] if kind.value == 5 => (u8::try_from(number.value).ok().map(Colour::Number), 2),
        [kind, rest @ ..] if kind.value == 2 => {
            let rest = if colons && rest.len() >= 4 { &rest[1..] } else { rest };
            let [red, green, blue, ..] = rest else { return (None, numbers.len()) };
            let exact = [red, green, blue].iter().try_fold(0, |all, part| Some(all << 8 | u8::try_from(part.value).ok()? as u32));
            (exact.map(Colour::Exact), 4)
        }
        _ => (None, numbers.len().min(1)),
    }
}
