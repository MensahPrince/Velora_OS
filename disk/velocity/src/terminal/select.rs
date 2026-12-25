//! Choosing text on a terminal with the mouse, to copy it, and what a program
//! gets when text is pasted.

use std::ops::Range;

use super::{Line, SECOND_HALF, Terminal};

/// How much a click chooses at a time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum By {
    Letter,
    Word,
    Line,
}

/// A line, counted from the first that ever was, and a place between two
/// cells, or before the first or behind the last.
type Place = (usize, usize);

pub(super) struct Chosen {
    by: By,
    /// Where it began: for words and lines, all of the first one.
    start: (Place, Place),
    from: Place,
    to: Place,
    text: String,
}

/// Whether it's part of a word: also what paths and addresses are made of.
fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == SECOND_HALF || "_-./~:@%+#?&=".contains(character)
}

impl Terminal {
    /// Begin to choose at `row`, and `halves` half cells from the left.
    pub fn choose(&mut self, row: usize, halves: usize, by: By) {
        self.chosen = None;
        let start = self.around(row, halves, by);
        self.chosen = Some(Chosen { by, start, from: start.0, to: start.1, text: String::new() });
        self.choose_to(row, halves);
    }

    /// Choose from there up to here.
    pub fn choose_to(&mut self, row: usize, halves: usize) {
        let Some(by) = self.chosen.as_ref().map(|chosen| chosen.by) else { return };
        let here = self.around(row, halves, by);
        let Some(chosen) = &mut self.chosen else { return };
        (chosen.from, chosen.to) = (chosen.start.0.min(here.0), chosen.start.1.max(here.1));
        let (from, to) = (chosen.from, chosen.to);
        let text = self.text_between(from, to);
        if let Some(chosen) = &mut self.chosen {
            chosen.text = text;
        }
    }

    pub fn choose_nothing(&mut self) {
        self.chosen = None;
    }

    /// The text that's chosen, if there's any.
    pub fn chosen(&self) -> Option<&str> {
        self.chosen.as_ref().map(|chosen| chosen.text.as_str()).filter(|text| !text.is_empty())
    }

    /// Which cells of `row` are.
    pub fn chosen_in(&self, row: usize) -> Range<usize> {
        let Some(chosen) = self.chosen.as_ref().filter(|chosen| !chosen.text.is_empty()) else { return 0..0 };
        let line = self.line_at(row);
        if !(chosen.from.0..=chosen.to.0).contains(&line) {
            return 0..0;
        }
        let from = if line == chosen.from.0 { chosen.from.1 } else { 0 };
        from..if line == chosen.to.0 { chosen.to.1 } else { self.width }
    }

    /// Something was written: what's chosen has to be what one sees there, or
    /// it isn't any more.
    pub(super) fn check_chosen(&mut self) {
        if let Some(chosen) = &self.chosen
            && (chosen.from.0 < self.dropped || self.text_between(chosen.from, chosen.to) != chosen.text)
        {
            self.chosen = None;
        }
    }

    /// What a program gets for text that's pasted.
    pub fn paste(&self, text: &str) -> Vec<u8> {
        // Enter sends a return. Other control characters could do anything,
        // such as end the marks around it.
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let text: String = text.chars().filter(|character| !character.is_control() || matches!(character, '\r' | '\t')).collect();
        if self.modes.paste { format!("\x1b[200~{text}\x1b[201~").into_bytes() } else { text.into_bytes() }
    }

    /// The number of the line that's seen in `row`.
    fn line_at(&self, row: usize) -> usize {
        self.dropped + self.history.len() - self.back + row
    }

    fn line(&self, number: usize) -> Option<&Line> {
        let at = number.checked_sub(self.dropped)?;
        self.history.get(at).or_else(|| self.lines.get(at - self.history.len()))
    }

    /// The letter, word or line there: from where to where.
    fn around(&self, row: usize, halves: usize, by: By) -> (Place, Place) {
        let number = self.line_at(row.min(self.height - 1));
        let cell = (halves / 2).min(self.width - 1);
        match by {
            By::Letter => {
                let mut place = halves.div_ceil(2).min(self.width);
                // (Not in the middle of a wide one.)
                if self.character(number, place) == SECOND_HALF {
                    place += 1;
                }
                ((number, place), (number, place))
            }
            By::Word => {
                if !is_word(self.character(number, cell)) {
                    return ((number, cell), (number, cell + 1));
                }
                let (mut from, mut to) = ((number, cell), (number, cell + 1));
                while let Some(before) = self.before(from).filter(|&(line, cell)| is_word(self.character(line, cell))) {
                    from = before;
                }
                while let Some(next) = self.behind(to).filter(|&(line, cell)| is_word(self.character(line, cell))) {
                    to = (next.0, next.1 + 1);
                }
                (from, to)
            }
            By::Line => {
                let (mut from, mut to) = (number, number);
                while from > self.dropped && self.goes_on(from - 1) {
                    from -= 1;
                }
                while self.goes_on(to) {
                    to += 1;
                }
                ((from, 0), (to, self.width))
            }
        }
    }

    fn goes_on(&self, number: usize) -> bool {
        self.line(number).is_some_and(|line| line.goes_on) && self.line(number + 1).is_some()
    }

    fn character(&self, number: usize, cell: usize) -> char {
        self.line(number).and_then(|line| line.cells.get(cell)).map_or(' ', |cell| cell.character)
    }

    /// The cell before a place, and the one behind it, over the edge if the
    /// line goes on there.
    fn before(&self, (number, place): Place) -> Option<Place> {
        match place.checked_sub(1) {
            Some(cell) => Some((number, cell)),
            None => (number > self.dropped && self.goes_on(number - 1)).then(|| (number - 1, self.width - 1)),
        }
    }

    fn behind(&self, (number, place): Place) -> Option<Place> {
        if place < self.width { Some((number, place)) } else { self.goes_on(number).then_some((number + 1, 0)) }
    }

    fn text_between(&self, from: Place, to: Place) -> String {
        let mut text = String::new();
        for number in from.0..=to.0 {
            let Some(line) = self.line(number) else { break };
            let first = if number == from.0 { from.1 } else { 0 };
            let last = if number == to.0 { to.1 } else { self.width }.min(line.cells.len());
            let goes_on = number < to.0 && line.goes_on;
            let begins = text.len();
            text.extend(line.cells.get(first..last).unwrap_or(&[]).iter().map(|cell| cell.character).filter(|one| *one != SECOND_HALF));
            // (Where a wide one didn't fit any more, there's a blank.)
            if goes_on && text.ends_with(' ') && self.character(number + 1, 1) == SECOND_HALF {
                text.pop();
            }
            if !goes_on {
                // Blanks that nothing follows are no text.
                if line.cells[last..].iter().all(|cell| cell.character == ' ') {
                    text.truncate(begins + text[begins..].trim_end_matches(' ').len());
                }
                if number < to.0 {
                    text.push('\n');
                }
            }
        }
        text
    }
}

/// Base64, as programs put text into escape sequences.
pub(super) fn from_base64(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let (mut bits, mut count) = (0u32, 0);
    for letter in text.trim_end_matches('=').bytes() {
        let value = match letter {
            b'A'..=b'Z' => letter - b'A',
            b'a'..=b'z' => letter - b'a' + 26,
            b'0'..=b'9' => letter - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        (bits, count) = (bits << 6 | value as u32, count + 6);
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Choose with half cells `from` and `to`.
    fn choose(terminal: &mut Terminal, from: (usize, usize), to: (usize, usize), by: By) -> String {
        terminal.choose(from.0, from.1, by);
        terminal.choose_to(to.0, to.1);
        terminal.chosen().unwrap_or("").to_string()
    }

    #[test]
    fn chooses() {
        let mut terminal = Terminal::new(10, 4);
        terminal.write(b"ls /bin/sh\r\none  two\r\n");
        assert_eq!(choose(&mut terminal, (0, 0), (0, 4), By::Letter), "ls");
        // From the middle of a letter on, it belongs to it. Backwards too.
        assert_eq!(choose(&mut terminal, (1, 6), (0, 7), By::Letter), "bin/sh\none");
        assert_eq!(choose(&mut terminal, (0, 0), (0, 0), By::Letter), "");
        assert_eq!(choose(&mut terminal, (1, 0), (1, 8), By::Letter), "one ");
        assert_eq!(choose(&mut terminal, (1, 10), (1, 18), By::Letter), "two");
        assert_eq!(choose(&mut terminal, (0, 12), (0, 12), By::Word), "/bin/sh");
        assert_eq!(choose(&mut terminal, (0, 12), (1, 1), By::Word), "/bin/sh\none");
        assert_eq!(choose(&mut terminal, (1, 12), (0, 19), By::Word), "/bin/sh\none  two");
        assert_eq!(choose(&mut terminal, (1, 0), (1, 0), By::Line), "one  two");
        assert_eq!(choose(&mut terminal, (0, 0), (3, 20), By::Letter), "ls /bin/sh\none  two\n\n");
        assert_eq!((terminal.chosen_in(0), terminal.chosen_in(3)), (0..10, 0..10));
    }

    #[test]
    fn long_lines_are_one() {
        let mut terminal = Terminal::new(10, 5);
        terminal.write(b"cat /usr/share/applications/x y\r\nend");
        assert_eq!(choose(&mut terminal, (1, 5), (1, 5), By::Word), "/usr/share/applications/x");
        assert_eq!(choose(&mut terminal, (2, 5), (2, 5), By::Line), "cat /usr/share/applications/x y");
        assert_eq!(choose(&mut terminal, (0, 0), (4, 20), By::Letter), "cat /usr/share/applications/x y\nend");
    }

    #[test]
    fn wide_ones_stay_whole() {
        let mut terminal = Terminal::new(5, 4);
        terminal.write("漢字漢字".as_bytes());
        assert_eq!(choose(&mut terminal, (0, 1), (0, 5), By::Letter), "字");
        assert_eq!(choose(&mut terminal, (0, 0), (1, 10), By::Letter), "漢字漢字");
    }

    #[test]
    fn stays_with_its_text() {
        let mut terminal = Terminal::new(10, 3);
        terminal.write(b"first\r\nsecond\r\n");
        assert_eq!(choose(&mut terminal, (1, 0), (1, 0), By::Word), "second");
        // It scrolls away, and is still that.
        terminal.write(b"3\r\n4\r\n5\r\n");
        assert_eq!((terminal.chosen(), terminal.chosen_in(0)), (Some("second"), 0..0));
        terminal.look_back(3);
        assert_eq!(terminal.chosen_in(1), 0..6);
        // Until something else is there.
        terminal.look_at_end();
        assert_eq!(choose(&mut terminal, (0, 0), (0, 0), By::Word), "4");
        terminal.write(b"\x1b[1;1Hx");
        assert_eq!(terminal.chosen(), None);
        // Or it's gone for good.
        assert_eq!(choose(&mut terminal, (1, 0), (1, 0), By::Word), "5");
        (0..6000).for_each(|_| terminal.write(b"\r\n"));
        assert_eq!(terminal.chosen(), None);
        terminal.write(b"a\r\nb\r\nc\r\nd");
        terminal.look_back(1);
        assert_eq!(choose(&mut terminal, (0, 0), (0, 0), By::Word), "a");
        terminal.write(b"\x1b[3J");
        assert_eq!(terminal.chosen(), None);
    }

    #[test]
    fn pastes() {
        let mut terminal = Terminal::new(10, 3);
        assert_eq!(terminal.paste("a\nb\r\nc\t\x1b[201~\x03"), b"a\rb\rc\t[201~");
        terminal.write(b"\x1b[?2004h");
        assert_eq!(terminal.paste("a\n\x1b[201~b"), b"\x1b[200~a\r[201~b\x1b[201~");
    }

    #[test]
    fn programs_copy() {
        let mut terminal = Terminal::new(10, 3);
        for (written, copied) in [
            ("\x1b]52;c;aGVsbG8gd29ybGQ=\x07", Some("hello world")),
            ("\x1b]52;;YWI\x1b\\", Some("ab")),
            ("\x1b]52;c;?\x07", None),
            ("\x1b]52;c;a*b\x07", None),
        ] {
            terminal.write(written.as_bytes());
            assert_eq!(terminal.take_copied().as_deref(), copied);
        }
        let long = "QUJD".repeat(100_000);
        terminal.write(format!("\x1b]52;c;{long}\x07").as_bytes());
        assert_eq!(terminal.take_copied().map(|text| text.len()), Some(300_000));
        assert!(terminal.take_answers().is_empty());
    }
}
