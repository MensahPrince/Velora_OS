//! A field to type in: one line of text, with a cursor, that can be chosen
//! from, copied and pasted. The same everywhere: see design.md.
//!
//! A program passes on the keys and the mouse, and does what `Did` says.

use crate::font::{self, BODY};
use crate::picture::{Area, Picture};
use crate::server::look::draw_panel;
use crate::style::Palette;
use crate::terminal::keys::{ALT, CONTROL, SHIFT, character};

/// The most characters that fit.
const MOST: usize = 1000;

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Field {
    text: String,
    /// Where the cursor is, in bytes, and where what's chosen began: the same
    /// if nothing is.
    at: usize,
    from: usize,
    /// How much room there is, and how far the text is moved to the left to
    /// have the cursor in it.
    room: i32,
    shift: i32,
}

/// What came of a key.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Did {
    /// It isn't one for a field.
    Nothing,
    /// Only the cursor or what's chosen is another, if that.
    Moved,
    Changed,
    /// This is to be copied. (After `Cut` the text has changed too.)
    Copy(String),
    Cut(String),
    /// What was copied is to be given to `insert`.
    Paste,
}

impl Field {
    /// An empty one, whose text has so much room.
    pub fn new(room: i32) -> Field {
        Field { room, ..Field::default() }
    }

    pub fn set_room(&mut self, room: i32) {
        if room != self.room {
            self.room = room;
            self.follow();
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn chosen(&self) -> &str {
        &self.text[self.from.min(self.at)..self.from.max(self.at)]
    }

    pub fn choose_all(&mut self) {
        (self.from, self.at) = (0, self.text.len());
        self.follow();
    }

    /// Choose from one place, in bytes, to another, where the cursor is then.
    pub fn choose(&mut self, from: usize, to: usize) {
        let known = |at: usize| if self.text.is_char_boundary(at) { at } else { self.text.len() };
        (self.from, self.at) = (known(from), known(to));
        self.follow();
    }

    /// Put `text` where the cursor is, in place of what's chosen.
    pub fn insert(&mut self, text: &str) {
        self.erase();
        let room = MOST.saturating_sub(self.text.chars().count());
        // (It's one line.)
        let text = text.trim_end_matches(['\r', '\n']).replace("\r\n", " ");
        let text: String = text.chars().map(|one| if matches!(one, '\n' | '\r' | '\t') { ' ' } else { one }).filter(|one| !one.is_control()).take(room).collect();
        self.text.insert_str(self.at, &text);
        self.go(self.at + text.len(), false);
    }

    fn erase(&mut self) {
        let (first, last) = (self.from.min(self.at), self.from.max(self.at));
        self.text.replace_range(first..last, "");
        self.go(first, false);
    }

    /// Move the cursor, and choose what it passes, or nothing.
    fn go(&mut self, to: usize, choosing: bool) {
        self.at = to;
        if !choosing {
            self.from = to;
        }
        self.follow();
    }

    fn follow(&mut self) {
        /// The cursor's own width.
        const CURSOR: i32 = 2;
        let (at, all) = (self.x(self.at), self.x(self.text.len()));
        let most = (all + CURSOR - self.room).max(0);
        self.shift = self.shift.clamp((at + CURSOR - self.room).max(0), at.max(0)).min(most);
    }

    /// How far from the text's beginning a place in it is.
    fn x(&self, at: usize) -> i32 {
        font::width(&self.text[..at], BODY)
    }

    /// The place before or behind the cursor, by a letter or by a word.
    fn before(&self, word: bool) -> usize {
        let text = &self.text[..self.at];
        if word {
            let words = text.trim_end_matches(|one: char| !one.is_alphanumeric());
            return words.trim_end_matches(char::is_alphanumeric).len();
        }
        text.char_indices().next_back().map_or(0, |(at, _)| at)
    }

    fn behind(&self, word: bool) -> usize {
        let text = &self.text[self.at..];
        let left = if word {
            text.trim_start_matches(|one: char| !one.is_alphanumeric()).trim_start_matches(char::is_alphanumeric)
        } else {
            text.char_indices().nth(1).map_or("", |(at, _)| &text[at..])
        };
        self.text.len() - left.len()
    }

    /// A key goes down, while `held` is held (see `terminal::keys`).
    pub fn key(&mut self, code: u32, held: u32) -> Did {
        let (shift, control) = (held & SHIFT != 0, held & CONTROL != 0);
        if held & ALT != 0 {
            return Did::Nothing;
        }
        let empty = self.at == self.from;
        match code {
            BACK | ON if !empty && !shift && !control => {
                // To the end of what was chosen.
                let to = if code == BACK { self.at.min(self.from) } else { self.at.max(self.from) };
                self.go(to, false);
            }
            BACK => self.go(self.before(control), shift),
            ON => self.go(self.behind(control), shift),
            HOME => self.go(0, shift),
            END => self.go(self.text.len(), shift),
            DELETE if shift => return self.cut(),
            BACKSPACE | DELETE => {
                if empty {
                    self.at = if code == BACKSPACE { self.before(control) } else { self.behind(control) };
                }
                let changed = self.at != self.from;
                self.erase();
                return if changed { Did::Changed } else { Did::Moved };
            }
            INSERT if shift => return Did::Paste,
            INSERT if control => return self.copy(),
            _ if control => match character(code, 0) {
                Some('a') => self.choose_all(),
                Some('c') => return self.copy(),
                Some('x') => return self.cut(),
                Some('v') => return Did::Paste,
                _ => return Did::Nothing,
            },
            _ => {
                let Some(letter) = character(code, held) else { return Did::Nothing };
                self.insert(letter.encode_utf8(&mut [0; 4]));
                return Did::Changed;
            }
        }
        Did::Moved
    }

    fn copy(&self) -> Did {
        if self.chosen().is_empty() { Did::Moved } else { Did::Copy(self.chosen().to_string()) }
    }

    fn cut(&mut self) -> Did {
        let text = self.chosen().to_string();
        if text.is_empty() {
            return Did::Moved;
        }
        self.erase();
        Did::Cut(text)
    }

    /// The button goes down, so far from where the text's room begins; or it
    /// was down and is `pulled` there.
    pub fn press(&mut self, x: i32, pulled: bool) {
        let x = x + self.shift;
        let places = self.text.char_indices().map(|(at, _)| at).chain([self.text.len()]);
        let nearest = places.min_by_key(|&at| (self.x(at) - x).abs()).unwrap_or(0);
        self.go(nearest, pulled);
    }

    /// The text in `area`, or a `hint` while there's none, and the cursor.
    pub fn draw(&self, to: &mut Picture, area: Area, hint: &str, palette: &Palette, clip: Area) {
        // (The cursor stands a little before the letter that it's at.)
        let clip = clip.within(Area { left: area.left - 2, ..area });
        let (left, top) = (area.left - self.shift, area.top + (area.height() - BODY.line) / 2);
        let line = Area { top: top - 1, bottom: top + BODY.line + 1, ..area };
        if self.text.is_empty() {
            font::write(to, area.left + 2, top, hint, BODY, palette.faint, clip);
        }
        font::write(to, left, top, &self.text, BODY, palette.words, clip);
        if self.at != self.from {
            let chosen = Area { left: left + self.x(self.at.min(self.from)), right: left + self.x(self.at.max(self.from)), ..line };
            draw_panel(to, chosen, 0, palette.accent, 255, clip);
            font::write(to, left, top, &self.text, BODY, palette.on_accent, clip.within(chosen));
        }
        let cursor = left + self.x(self.at) - (self.at > 0) as i32;
        draw_panel(to, Area { left: cursor, right: cursor + 2, ..line }, 0, palette.accent, 255, clip);
    }
}

const BACKSPACE: u32 = 14;
const HOME: u32 = 102;
const BACK: u32 = 105;
const ON: u32 = 106;
const END: u32 = 107;
const INSERT: u32 = 110;
const DELETE: u32 = 111;

#[cfg(test)]
mod tests {
    use super::*;

    const A: u32 = 30;
    const C: u32 = 46;
    const X: u32 = 45;
    const V: u32 = 47;

    fn field(text: &str) -> Field {
        let mut field = Field::new(100);
        field.insert(text);
        field
    }

    #[test]
    fn types_and_erases() {
        let mut field = field("");
        assert_eq!((field.key(A, SHIFT), field.key(C, 0), field.text()), (Did::Changed, Did::Changed, "Ac"));
        field.key(BACK, 0);
        field.insert("ü\nb\u{1b}");
        assert_eq!(field.text(), "Aü bc");
        (0..3).for_each(|_| assert_eq!(field.key(BACKSPACE, 0), Did::Changed));
        assert_eq!((field.key(DELETE, 0), field.text()), (Did::Changed, "A"));
        assert_eq!((field.key(BACKSPACE, 0), field.key(BACKSPACE, 0), field.text()), (Did::Changed, Did::Moved, ""));
    }

    #[test]
    fn chooses_and_copies() {
        let mut field = field("one two, three");
        assert_eq!(field.key(C, CONTROL), Did::Moved);
        field.key(BACK, SHIFT | CONTROL);
        assert_eq!((field.key(C, CONTROL), field.chosen()), (Did::Copy("three".to_string()), "three"));
        field.key(BACK, SHIFT | CONTROL);
        assert_eq!(field.key(X, CONTROL), Did::Cut("two, three".to_string()));
        assert_eq!((field.key(V, CONTROL), field.text()), (Did::Paste, "one "));
        field.key(A, CONTROL);
        field.insert("new");
        assert_eq!(field.text(), "new");
        // From what's chosen to one of its ends.
        field.key(A, CONTROL);
        field.key(BACK, 0);
        field.insert("a ");
        assert_eq!(field.text(), "a new");
        field.key(ON, CONTROL);
        assert_eq!((field.key(BACKSPACE, CONTROL), field.text()), (Did::Changed, "a "));
        // Keys that aren't for it.
        assert_eq!([(28, 0), (1, 0), (103, 0), (A, ALT), (31, CONTROL)].map(|(code, held)| field.key(code, held)), [const { Did::Nothing }; 5]);
    }

    #[test]
    fn the_cursor_stays_in_sight() {
        let mut field = field("a long line that doesn't fit into so little room");
        let mut seen = |code: u32, times: usize| {
            for _ in 0..times {
                field.key(code, 0);
                let x = field.x(field.at) - field.shift;
                assert!((0..=98).contains(&x), "{x}");
            }
            field.shift
        };
        let end = seen(END, 1);
        assert!(end > 100);
        // The text moves only when it has to.
        assert_eq!(seen(BACK, 3), end);
        assert_eq!(seen(BACK, 60), 0);
        assert_eq!(seen(ON, 3), 0);
        assert_eq!(seen(ON, 60), end);
        seen(BACKSPACE, 60);
    }

    #[test]
    fn by_mouse() {
        let mut field = field("wide will");
        field.press(-5, false);
        field.press(field.x(4) + 1, true);
        assert_eq!(field.chosen(), "wide");
        field.press(1000, false);
        assert_eq!((field.chosen(), field.at), ("", 9));
    }
}
