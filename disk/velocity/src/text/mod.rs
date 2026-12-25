//! A text of many lines that can be changed: what `meridian` works on, and
//! any other program with more than a line to write.
//!
//! - here: the lines, the cursor, what's chosen, and undoing
//! - `page`: how it's laid out and drawn, and what the mouse and the keys do
//! - `file`: reading it from a file and saving it
//! - `kept`: copies of what isn't saved yet, for when something goes wrong

pub mod file;
pub mod kept;
pub mod page;

/// A place in it: before the byte `at` of a line.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Place {
    pub line: usize,
    pub at: usize,
}

impl Place {
    pub fn new(line: usize, at: usize) -> Place {
        Place { line, at }
    }

    /// Where `text` ends, if it begins here.
    fn after(self, text: &str) -> Place {
        match text.rfind('\n') {
            Some(last) => Place::new(self.line + text.bytes().filter(|byte| *byte == b'\n').count(), text.len() - last - 1),
            None => Place::new(self.line, self.at + text.len()),
        }
    }
}

/// At a place, `out` was taken out and `put` put in.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Edit {
    at: Place,
    out: String,
    put: String,
}

/// What kind of change it was: several of a kind in a row are undone at once.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum How {
    Typed,
    ErasedBack,
    ErasedOn,
    Other,
}

/// What's undone at once.
#[derive(Clone, Debug)]
struct Step {
    edits: Vec<Edit>,
    how: How,
    /// The cursor and where what's chosen began, before it and after.
    before: (Place, Place),
    after: (Place, Place),
}

impl Step {
    fn size(&self) -> usize {
        self.edits.iter().map(|edit| edit.out.len() + edit.put.len() + size_of::<Edit>()).sum()
    }
}

/// How much is kept to be undone, in bytes.
const MOST_UNDONE: usize = 32 << 20;

/// So many lines from this one on were replaced by so many others.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Change {
    line: usize,
    out: usize,
    put: usize,
}

pub struct Text {
    /// (There's always one. Without the ends of the lines.)
    lines: Vec<String>,
    /// The cursor, and where what's chosen began: the same if nothing is.
    at: Place,
    from: Place,
    done: Vec<Step>,
    undone: Vec<Step>,
    /// How much `done` holds.
    held: usize,
    /// How many steps were done when it was saved, if one can get back there.
    saved: Option<usize>,
    /// The next change may belong to the last step.
    going_on: bool,
    /// What the layout hasn't seen yet.
    changes: Vec<Change>,
    version: u64,
}

pub fn is_word(one: char) -> bool {
    one.is_alphanumeric() || one == '_'
}

impl Text {
    pub fn new(text: &str) -> Text {
        let lines: Vec<String> = text.split('\n').map(String::from).collect();
        let changes = vec![Change { line: 0, out: 0, put: lines.len() }];
        Text { lines, at: Place::default(), from: Place::default(), done: Vec::new(), undone: Vec::new(), held: 0, saved: Some(0), going_on: false, changes, version: 0 }
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn at(&self) -> Place {
        self.at
    }

    /// Another number after each change.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    /// Whether it's different from what was saved.
    pub fn is_changed(&self) -> bool {
        self.saved != Some(self.done.len())
    }

    pub fn is_saved(&mut self) {
        self.saved = Some(self.done.len());
        self.going_on = false;
    }

    /// It isn't in any file as it is.
    pub fn never_saved(&mut self) {
        self.saved = None;
    }

    /// The first and the last place of what's chosen.
    pub fn chosen(&self) -> (Place, Place) {
        (self.at.min(self.from), self.at.max(self.from))
    }

    pub fn end(&self) -> Place {
        let line = self.lines.len() - 1;
        Place::new(line, self.lines[line].len())
    }

    pub fn between(&self, from: Place, to: Place) -> String {
        if from.line == to.line {
            return self.lines[from.line][from.at..to.at].to_string();
        }
        let mut text = self.lines[from.line][from.at..].to_string();
        for line in &self.lines[from.line + 1..to.line] {
            text.push('\n');
            text.push_str(line);
        }
        text.push('\n');
        text.push_str(&self.lines[to.line][..to.at]);
        text
    }

    /// The nearest place there is.
    fn known(&self, place: Place) -> Place {
        let line = place.line.min(self.lines.len() - 1);
        let mut at = place.at.min(self.lines[line].len());
        while !self.lines[line].is_char_boundary(at) {
            at -= 1;
        }
        Place { line, at }
    }

    /// Move the cursor, and choose what it passes, or nothing.
    pub fn go(&mut self, to: Place, choosing: bool) {
        self.at = self.known(to);
        if !choosing {
            self.from = self.at;
        }
        self.going_on = false;
    }

    pub fn choose(&mut self, from: Place, to: Place) {
        (self.from, self.at, self.going_on) = (self.known(from), self.known(to), false);
    }

    /// The place before another, by a letter or by a word.
    pub fn before(&self, place: Place, word: bool) -> Place {
        let text = &self.lines[place.line][..place.at];
        if text.is_empty() {
            return if place.line == 0 { place } else { Place::new(place.line - 1, self.lines[place.line - 1].len()) };
        }
        let at = if word {
            text.trim_end_matches(|one: char| !is_word(one)).trim_end_matches(is_word).len()
        } else {
            text.char_indices().next_back().map_or(0, |(at, _)| at)
        };
        Place { at, ..place }
    }

    pub fn behind(&self, place: Place, word: bool) -> Place {
        let line = &self.lines[place.line];
        let text = &line[place.at..];
        if text.is_empty() {
            return if place.line + 1 == self.lines.len() { place } else { Place::new(place.line + 1, 0) };
        }
        let left = if word {
            text.trim_start_matches(|one: char| !is_word(one)).trim_start_matches(is_word).len()
        } else {
            text.char_indices().nth(1).map_or(0, |(at, _)| text.len() - at)
        };
        Place { at: line.len() - left, ..place }
    }

    /// The word there, or whatever else is together there.
    pub fn word(&self, place: Place) -> (Place, Place) {
        let line = &self.lines[place.line];
        let kind = |one: char| if is_word(one) { 0 } else if one.is_whitespace() { 1 } else { 2 };
        let Some(own) = line[place.at..].chars().next().or(line.chars().next_back()).map(kind) else { return (place, place) };
        let from = line[..place.at].trim_end_matches(|one| kind(one) == own).len();
        let to = line.len() - line[place.at..].trim_start_matches(|one| kind(one) == own).len();
        (Place { at: from, ..place }, Place { at: to, ..place })
    }

    /// Replace what's between two places, and tell what was there.
    fn swap(&mut self, from: Place, to: Place, text: &str) -> String {
        let out = self.between(from, to);
        let rest = self.lines[to.line].split_off(to.at);
        self.lines[from.line].truncate(from.at);
        let mut parts = text.split('\n');
        self.lines[from.line].push_str(parts.next().unwrap_or(""));
        let mut new: Vec<String> = parts.map(String::from).collect();
        new.last_mut().unwrap_or(&mut self.lines[from.line]).push_str(&rest);
        self.changes.push(Change { line: from.line, out: to.line - from.line + 1, put: new.len() + 1 });
        if to.line > from.line || !new.is_empty() {
            self.lines.splice(from.line + 1..=to.line, new);
        }
        self.version += 1;
        out
    }

    /// Do what `edits` say, one after the other, as one step.
    fn perform(&mut self, edits: Vec<(Place, Place, String)>, how: How, cursor: impl FnOnce(&Text) -> (Place, Place)) {
        let before = (self.at, self.from);
        let edits: Vec<Edit> = edits.into_iter().map(|(from, to, put)| Edit { at: from, out: self.swap(from, to, &put), put }).filter(|edit| edit.out != edit.put).collect();
        let (at, from) = cursor(self);
        (self.at, self.from) = (self.known(at), self.known(from));
        let after = (self.at, self.from);
        if edits.is_empty() {
            return;
        }
        self.undone.clear();
        if self.saved.is_some_and(|saved| saved > self.done.len()) {
            self.saved = None;
        }
        let joined = self.going_on && self.saved != Some(self.done.len()) && self.join(&edits, how, after);
        if !joined {
            let step = Step { edits, how, before, after };
            self.held += step.size();
            self.done.push(step);
        }
        self.going_on = how != How::Other;
        // The oldest are forgotten first, but never the last one.
        let mut old = 0;
        while self.held > MOST_UNDONE && old + 1 < self.done.len() {
            self.held -= self.done[old].size();
            old += 1;
        }
        if old > 0 {
            self.done.drain(..old);
            self.saved = self.saved.and_then(|saved| saved.checked_sub(old));
        }
    }

    /// Make it part of the last step, if it goes on with that.
    fn join(&mut self, edits: &[Edit], how: How, after: (Place, Place)) -> bool {
        let Some(last) = self.done.last_mut().filter(|last| last.how == how) else { return false };
        let ([old], [new]) = (&mut last.edits[..], edits) else { return false };
        let ends_word = |text: &str| text.ends_with(char::is_whitespace);
        match how {
            How::Typed if new.out.is_empty() && old.at.after(&old.put) == new.at && (!ends_word(&old.put) || ends_word(&new.put)) => old.put.push_str(&new.put),
            How::ErasedBack if new.at.after(&new.out) == old.at => {
                old.out.insert_str(0, &new.out);
                old.at = new.at;
            }
            How::ErasedOn if new.at == old.at => old.out.push_str(&new.out),
            _ => return false,
        }
        self.held += new.out.len() + new.put.len();
        last.after = after;
        true
    }

    /// Put `text` where the cursor is, in place of what's chosen. Each kind of
    /// line's end becomes the one that's used here.
    pub fn insert(&mut self, text: &str) {
        let text = clean(text);
        self.put(text, How::Other);
    }

    pub fn type_in(&mut self, letter: char) {
        self.put(letter.to_string(), How::Typed);
    }

    fn put(&mut self, text: String, how: How) {
        let (from, to) = self.chosen();
        let end = from.after(&text);
        self.perform(vec![(from, to, text)], how, |_| (end, end));
    }

    /// A new line, as far in as this one.
    pub fn new_line(&mut self) {
        let (from, _) = self.chosen();
        let line = &self.lines[from.line][..from.at];
        let margin = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        let text = format!("\n{margin}");
        self.put(text, How::Other);
    }

    /// Erase what's chosen, or what's before the cursor or behind it.
    pub fn erase(&mut self, on: bool, word: bool) {
        let (mut from, mut to) = self.chosen();
        let mut how = How::Other;
        if from == to {
            if on { to = self.behind(to, word) } else { from = self.before(from, word) }
            how = if on { How::ErasedOn } else { How::ErasedBack };
        }
        self.perform(vec![(from, to, String::new())], how, |_| (from, from));
    }

    /// Move the lines that are chosen in or out by a tab, or by spaces.
    pub fn shift_lines(&mut self, out: bool, by: &str) {
        let (from, to) = self.chosen();
        // (A line of which nothing is chosen doesn't count.)
        let last = if to.at == 0 && to.line > from.line { to.line - 1 } else { to.line };
        let spaces = if by == "\t" { 4 } else { by.len() };
        let taken = |line: &str| if line.starts_with('\t') { 1 } else { line.bytes().take(spaces).take_while(|byte| *byte == b' ').count() };
        let mut edits = Vec::new();
        for line in from.line..=last {
            let start = Place::new(line, 0);
            if out {
                edits.push((start, Place::new(line, taken(&self.lines[line])), String::new()));
            } else if !self.lines[line].is_empty() {
                edits.push((start, start, by.to_string()));
            }
        }
        let much: Vec<(usize, i64)> = edits.iter().map(|(from, to, put)| (from.line, put.len() as i64 - to.at as i64)).collect();
        let moved = |place: Place| {
            let by = much.iter().find(|(line, _)| *line == place.line).map_or(0, |(_, by)| *by);
            // What begins with the line goes on doing so.
            if place.at == 0 && from != to { place } else { Place::new(place.line, (place.at as i64 + by).max(0) as usize) }
        };
        let cursor = (moved(self.at), moved(self.from));
        self.perform(edits, How::Other, |_| cursor);
    }

    /// Replace each of these (in order, and none in another) at once.
    pub fn replace(&mut self, found: &[Found], with: &str) {
        let with = clean(with);
        // (From the last on, so that those before stay where they are.)
        let edits: Vec<_> = found.iter().rev().map(|found| (found.from(), found.to(), with.clone())).collect();
        let Some(&first) = found.first() else { return };
        let end = first.from().after(&with);
        self.perform(edits, How::Other, |_| (end, end));
    }

    /// Have another text, which can be undone too.
    pub fn become_other(&mut self, text: String) {
        let end = self.end();
        self.perform(vec![(Place::default(), end, text)], How::Other, |_| (Place::default(), Place::default()));
    }

    pub fn can_undo(&self) -> bool {
        !self.done.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }

    pub fn undo(&mut self) {
        let Some(step) = self.done.pop() else { return };
        self.held -= step.size();
        for edit in step.edits.iter().rev() {
            self.swap(edit.at, edit.at.after(&edit.put), &edit.out);
        }
        (self.at, self.from) = step.before;
        self.going_on = false;
        self.undone.push(step);
    }

    pub fn redo(&mut self) {
        let Some(step) = self.undone.pop() else { return };
        for edit in &step.edits {
            self.swap(edit.at, edit.at.after(&edit.out), &edit.put);
        }
        (self.at, self.from) = step.after;
        self.going_on = false;
        self.held += step.size();
        self.done.push(step);
    }

    pub fn words(&self) -> usize {
        self.lines.iter().map(|line| line.split_whitespace().filter(|word| word.contains(char::is_alphanumeric)).count()).sum()
    }

    /// Everywhere that `wanted`, a part of a line, is. Capitals don't matter.
    pub fn find(&self, wanted: &str) -> Vec<Found> {
        let wanted: Vec<char> = wanted.chars().map(small).collect();
        let lines = self.lines.iter().enumerate();
        lines.flat_map(|(line, text)| parts(text, &wanted).into_iter().map(move |(from, to)| Found { line, from, to })).collect()
    }
}

/// Where in `text` something is. Capitals don't matter.
pub fn find_in(text: &str, wanted: &str) -> Vec<(usize, usize)> {
    parts(text, &wanted.chars().map(small).collect::<Vec<_>>())
}

fn parts(text: &str, wanted: &[char]) -> Vec<(usize, usize)> {
    let mut all = Vec::new();
    let Some(&first) = wanted.first() else { return all };
    let mut letters = text.char_indices();
    while let Some((at, letter)) = letters.next() {
        if small(letter) != first {
            continue;
        }
        let mut ahead = letters.clone();
        if wanted[1..].iter().all(|wanted| ahead.next().is_some_and(|(_, one)| small(one) == *wanted)) {
            all.push((at, text.len() - ahead.as_str().len()));
            letters = ahead;
        }
    }
    all
}

/// (One letter for one: a few have two when they're small.)
fn small(letter: char) -> char {
    if letter.is_ascii() { letter.to_ascii_lowercase() } else { letter.to_lowercase().next().unwrap_or(letter) }
}

/// Without what has no place in a text.
fn clean(text: &str) -> String {
    text.replace("\r\n", "\n").chars().map(|one| if one == '\r' { '\n' } else { one }).filter(|one| !one.is_control() || matches!(one, '\n' | '\t')).collect()
}

/// A part of a line that was looked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    pub line: usize,
    pub from: usize,
    pub to: usize,
}

impl Found {
    pub fn from(&self) -> Place {
        Place::new(self.line, self.from)
    }

    pub fn to(&self) -> Place {
        Place::new(self.line, self.to)
    }
}

/// Numbers that look random, but are the same each time.
#[cfg(test)]
pub(crate) struct Dice(pub u64);

#[cfg(test)]
impl Dice {
    pub fn roll(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % below.max(1) as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &Text) -> String {
        text.lines.join("\n")
    }

    fn typed(text: &mut Text, letters: &str) {
        letters.chars().for_each(|letter| text.type_in(letter));
    }

    #[test]
    fn undoes_word_by_word() {
        let mut text = Text::new("");
        typed(&mut text, "one two  three");
        assert!(text.is_changed());
        text.undo();
        assert_eq!(all(&text), "one two  ");
        text.undo();
        text.undo();
        assert_eq!((all(&text).as_str(), text.is_changed(), text.can_undo()), ("", false, false));
        (0..5).for_each(|_| text.redo());
        assert_eq!((all(&text).as_str(), text.at()), ("one two  three", Place::new(0, 14)));
        // Erasing is one step, and typing after that another.
        (0..5).for_each(|_| text.erase(false, false));
        typed(&mut text, "3");
        text.undo();
        assert_eq!(all(&text), "one two  ");
        text.undo();
        assert_eq!(all(&text), "one two  three");
    }

    #[test]
    fn knows_whether_it_is_saved() {
        let mut text = Text::new("a");
        typed(&mut text, "b");
        text.is_saved();
        typed(&mut text, "c");
        assert!(text.is_changed());
        text.undo();
        assert_eq!((all(&text).as_str(), text.is_changed()), ("ba", false));
        text.undo();
        assert!(text.is_changed());
        // What was saved can't be got back to any more.
        typed(&mut text, "x");
        assert!(text.is_changed());
        text.undo();
        assert!(text.is_changed());
        // Replacing something with itself is no change.
        text.is_saved();
        text.choose(Place::new(0, 0), Place::new(0, 1));
        text.insert("a");
        assert!(!text.is_changed());
    }

    #[test]
    fn chooses_words_and_moves_lines() {
        let mut text = Text::new("let a_b = 1;\n\n  if x {");
        assert_eq!(text.word(Place::new(0, 5)), (Place::new(0, 4), Place::new(0, 7)));
        assert_eq!(text.word(Place::new(1, 0)), (Place::new(1, 0), Place::new(1, 0)));
        assert_eq!(text.behind(Place::new(0, 12), true), Place::new(1, 0));
        assert_eq!(text.before(Place::new(2, 0), true), Place::new(1, 0));
        text.choose(Place::new(0, 0), Place::new(2, 3));
        text.shift_lines(false, "    ");
        assert_eq!(all(&text), "    let a_b = 1;\n\n      if x {");
        assert_eq!(text.chosen(), (Place::new(0, 0), Place::new(2, 7)));
        text.shift_lines(true, "    ");
        text.shift_lines(true, "    ");
        assert_eq!(all(&text), "let a_b = 1;\n\nif x {");
        text.go(Place::new(2, 6), false);
        text.insert("\r\n\tb\rc\u{1b}");
        assert_eq!(all(&text), "let a_b = 1;\n\nif x {\n\tb\nc");
        text.go(Place::new(3, 2), false);
        text.new_line();
        assert_eq!(all(&text), "let a_b = 1;\n\nif x {\n\tb\n\t\nc");
    }

    #[test]
    fn finds_and_replaces() {
        let mut text = Text::new("The lamp, a LAMP\nÄlamplamp äl");
        let found = text.find("lamp");
        assert_eq!(found.iter().map(|found| (found.line, found.from)).collect::<Vec<_>>(), [(0, 4), (0, 12), (1, 2), (1, 6)]);
        assert_eq!(text.find("äL").len(), 2);
        assert_eq!((text.find("").len(), text.find("lamps").len()), (0, 0));
        text.replace(&found, "sun");
        assert_eq!(all(&text), "The sun, a sun\nÄsunsun äl");
        text.undo();
        assert_eq!(all(&text), "The lamp, a LAMP\nÄlamplamp äl");
    }

    #[test]
    fn whatever_is_done_can_be_undone() {
        const PARTS: [&str; 9] = ["a", " ", "\n", "ü", "word", "x\ny\nz", "\t", "", "two words "];
        for seed in 1..200 {
            let mut dice = Dice(seed * 7919);
            let start: String = (0..dice.roll(30)).map(|_| PARTS[dice.roll(9)]).collect();
            let mut text = Text::new(&start);
            // What it has to be, worked out in a simpler way.
            let mut model = start.clone();
            let whole = |lines: &[String], place: Place| lines[..place.line].iter().map(|line| line.len() + 1).sum::<usize>() + place.at;
            for _ in 0..60 {
                let somewhere = |text: &Text, dice: &mut Dice| {
                    let line = dice.roll(text.lines.len());
                    text.known(Place::new(line, dice.roll(text.lines[line].len() + 1)))
                };
                match dice.roll(9) {
                    0 | 1 => {
                        let (from, to) = (somewhere(&text, &mut dice), somewhere(&text, &mut dice));
                        text.choose(from, to);
                    }
                    2 => {
                        let to = somewhere(&text, &mut dice);
                        text.go(to, false);
                    }
                    3 | 4 => {
                        let (from, to) = text.chosen();
                        let (from, to) = (whole(&text.lines, from), whole(&text.lines, to));
                        let part = PARTS[dice.roll(9)];
                        model.replace_range(from..to, part);
                        text.insert(part);
                        assert_eq!(whole(&text.lines, text.at()), from + part.len());
                    }
                    5 | 6 => {
                        let (from, to) = text.chosen();
                        let (from, to) = (whole(&text.lines, from), whole(&text.lines, to));
                        model.replace_range(from..to, "q");
                        text.type_in('q');
                    }
                    7 => {
                        let on = dice.roll(2) == 0;
                        let word = dice.roll(2) == 0;
                        let (mut from, mut to) = text.chosen();
                        if from == to {
                            if on { to = text.behind(to, word) } else { from = text.before(from, word) }
                        }
                        model.replace_range(whole(&text.lines, from)..whole(&text.lines, to), "");
                        text.erase(on, word);
                    }
                    _ => {
                        // There and back again.
                        let times = dice.roll(4).min(text.done.len());
                        (0..times).for_each(|_| text.undo());
                        (0..times).for_each(|_| text.redo());
                    }
                }
                assert_eq!(all(&text), model, "seed {seed}");
                assert_eq!(text.held, text.done.iter().map(Step::size).sum::<usize>(), "seed {seed}");
            }
            while text.can_undo() {
                text.undo();
            }
            assert_eq!((all(&text), text.held, text.is_changed()), (start, 0, false), "seed {seed}");
            while text.can_redo() {
                text.redo();
            }
            assert_eq!(all(&text), model, "seed {seed}");
        }
    }
}
