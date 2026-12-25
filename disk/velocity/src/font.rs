//! Smooth letters: reads the outlines in TrueType fonts, and works out how
//! much of each pixel a letter covers. The fonts are in `font/`, made by
//! `scripts/make-desktop-fonts.py`.
//!
//! There's no hinting (letters aren't bent to fit the pixels) and no kerning
//! (pairs of letters aren't moved closer).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::picture::{Area, LETTER_HEIGHT, LETTER_WIDTH, Picture};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Face {
    Regular,
    Semibold,
    Mono,
    MonoBold,
}

/// A kind of text: see design.md.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Style {
    face: Face,
    /// In hundredths of a pixel.
    size: u32,
    /// How high a line is, in pixels.
    pub line: i32,
}

pub const NOTE: Style = Style { face: Face::Regular, size: 1200, line: 16 };
pub const BODY: Style = Style { face: Face::Regular, size: 1400, line: 20 };
pub const TITLE: Style = Style { face: Face::Semibold, size: 1400, line: 20 };
/// For questions.
pub const LARGE: Style = Style { face: Face::Semibold, size: 2000, line: 28 };
/// For the terminal: 0.6 of its size wide, which is just its cells' width.
const CELL: Style = Style { face: Face::Mono, size: 1333, line: LETTER_HEIGHT };
const CELL_BOLD: Style = Style { face: Face::MonoBold, ..CELL };

/// For texts, as large as one likes: of letters that are as wide as they are,
/// or that are all as wide.
pub fn plain(size: u32) -> Style {
    Style { face: Face::Regular, size: size * 100, line: (size as i32 * 12 + 3) / 7 }
}

pub fn even(size: u32) -> Style {
    Style { face: Face::Mono, size: size * 100, line: (size as i32 * 20 + 6) / 13 }
}

static REGULAR: &[u8] = include_bytes!("../../../font/sans-regular.ttf");
static SEMIBOLD: &[u8] = include_bytes!("../../../font/sans-semibold.ttf");
static MONO: &[u8] = include_bytes!("../../../font/mono-regular.ttf");
static MONO_BOLD: &[u8] = include_bytes!("../../../font/mono-bold.ttf");

type Point = (f32, f32);

/// A font's file, and where the parts of it that matter are.
#[derive(Clone, Copy)]
struct Font {
    data: &'static [u8],
    characters: usize,
    outlines: usize,
    places: usize,
    long_places: bool,
    widths: usize,
    width_count: usize,
    glyphs: usize,
    /// Its units in the size, and how far it goes up and down from the line
    /// that letters stand on.
    units: f32,
    up: f32,
    down: f32,
}

impl Font {
    /// These are our own files: with a broken one there's nothing to be done.
    fn read(data: &'static [u8]) -> Font {
        let mut font = Font { data, characters: 0, outlines: 0, places: 0, long_places: false, widths: 0, width_count: 0, glyphs: 0, units: 1.0, up: 0.0, down: 0.0 };
        let table = |name: &[u8; 4]| {
            let found = (0..font.number(4)).map(|index| 12 + 16 * index).find(|&at| &data[at..at + 4] == name);
            font.long(found.expect("the font lacks a table") + 8)
        };
        let (head, across, most) = (table(b"head"), table(b"hhea"), table(b"maxp"));
        // (Of the tables of characters there's one, of the plain kind.)
        let characters = table(b"cmap");
        let characters = characters + font.long(characters + 8);
        let (outlines, places, widths) = (table(b"glyf"), table(b"loca"), table(b"hmtx"));
        let units = font.number(head + 18) as f32;
        let (up, down) = (font.signed(across + 4) as f32 / units, -font.signed(across + 6) as f32 / units);
        let (long_places, width_count, glyphs) = (font.number(head + 50) == 1, font.number(across + 34), font.number(most + 4));
        font = Font { characters, outlines, places, long_places, widths, width_count, glyphs, units, up, down, ..font };
        font
    }

    fn number(&self, at: usize) -> usize {
        u16::from_be_bytes([self.data[at], self.data[at + 1]]) as usize
    }

    fn signed(&self, at: usize) -> i32 {
        self.number(at) as u16 as i16 as i32
    }

    fn long(&self, at: usize) -> usize {
        self.number(at) << 16 | self.number(at + 2)
    }

    /// The number of a character's glyph. 0 is the one for what isn't there.
    fn glyph(&self, character: char) -> usize {
        let Ok(wanted) = u16::try_from(character as u32) else { return 0 };
        let wanted = wanted as usize;
        // Ranges of characters, in order: all their ends, then all their
        // starts, and what to add to a number or where to look it up.
        let twice = self.number(self.characters + 6);
        let ends = self.characters + 14;
        let Some(range) = (0..twice).step_by(2).find(|&range| self.number(ends + range) >= wanted) else { return 0 };
        let starts = ends + twice + 2;
        let first = self.number(starts + range);
        if first > wanted {
            return 0;
        }
        let more = self.number(starts + twice + range);
        let place = starts + 2 * twice + range;
        let glyph = match self.number(place) {
            0 => (wanted + more) & 0xFFFF,
            offset => match self.number(place + offset + 2 * (wanted - first)) {
                0 => 0,
                glyph => (glyph + more) & 0xFFFF,
            },
        };
        if glyph < self.glyphs { glyph } else { 0 }
    }

    /// How far the next letter is, as a part of the size.
    fn width(&self, glyph: usize) -> f32 {
        self.number(self.widths + 4 * glyph.min(self.width_count - 1)) as f32 / self.units
    }

    /// The straight lines that a glyph's edge is made of, once `place` has put
    /// its points where they belong.
    fn lines(&self, glyph: usize, place: &dyn Fn(Point) -> Point, line: &mut dyn FnMut(Point, Point), depth: u32) {
        let at = |index: usize| if self.long_places { self.long(self.places + 4 * index) } else { 2 * self.number(self.places + 2 * index) };
        let (from, to) = (at(glyph), at(glyph + 1));
        if from >= to || depth > 4 {
            return; // Nothing to see, such as a space.
        }
        let from = self.outlines + from;
        match self.signed(from) {
            count @ 0.. => self.contours(from + 10, count as usize, place, line),
            _ => self.pieces(from + 10, place, line, depth),
        }
    }

    /// A glyph made of others, such as a letter and its accent.
    fn pieces(&self, mut at: usize, place: &dyn Fn(Point) -> Point, line: &mut dyn FnMut(Point, Point), depth: u32) {
        const WORDS: usize = 1;
        const SCALE: usize = 8;
        const MORE: usize = 0x20;
        const TWO_SCALES: usize = 0x40;
        const FOUR_SCALES: usize = 0x80;
        loop {
            let (flags, glyph) = (self.number(at), self.number(at + 2));
            at += 4;
            let (x, y) = if flags & WORDS != 0 { (self.signed(at), self.signed(at + 2)) } else { (self.data[at] as i8 as i32, self.data[at + 1] as i8 as i32) };
            at += if flags & WORDS != 0 { 4 } else { 2 };
            let part = |index: usize| self.signed(at + 2 * index) as f32 / 16384.0;
            let (scales, bytes) = if flags & SCALE != 0 {
                ([part(0), 0.0, 0.0, part(0)], 2)
            } else if flags & TWO_SCALES != 0 {
                ([part(0), 0.0, 0.0, part(1)], 4)
            } else if flags & FOUR_SCALES != 0 {
                ([part(0), part(1), part(2), part(3)], 8)
            } else {
                ([1.0, 0.0, 0.0, 1.0], 0)
            };
            at += bytes;
            let inner = |(px, py): Point| place((px * scales[0] + py * scales[2] + x as f32, px * scales[1] + py * scales[3] + y as f32));
            self.lines(glyph, &inner, line, depth + 1);
            if flags & MORE == 0 {
                return;
            }
        }
    }

    fn contours(&self, at: usize, count: usize, place: &dyn Fn(Point) -> Point, line: &mut dyn FnMut(Point, Point)) {
        const ON: u8 = 1;
        const SHORT: [u8; 2] = [2, 4];
        const REPEAT: u8 = 8;
        const SAME: [u8; 2] = [16, 32];
        if count == 0 {
            return;
        }
        let ends: Vec<usize> = (0..count).map(|index| self.number(at + 2 * index)).collect();
        let total = ends[count - 1] + 1;
        let mut at = at + 2 * count;
        at += 2 + self.number(at); // (instructions for hinting)
        let mut flags = Vec::with_capacity(total);
        while flags.len() < total {
            let flag = self.data[at];
            at += 1;
            let mut times = 1;
            if flag & REPEAT != 0 {
                times += self.data[at] as usize;
                at += 1;
            }
            flags.extend(std::iter::repeat_n(flag, times));
        }
        // All across, then all up, each as the way from the one before.
        let mut points = vec![(0.0, 0.0); total];
        for way in 0..2 {
            let mut now = 0;
            for (point, flag) in points.iter_mut().zip(&flags) {
                now += match (flag & SHORT[way] != 0, flag & SAME[way] != 0) {
                    (true, positive) => {
                        at += 1;
                        if positive { self.data[at - 1] as i32 } else { -(self.data[at - 1] as i32) }
                    }
                    (false, true) => 0,
                    (false, false) => {
                        at += 2;
                        self.signed(at - 2)
                    }
                };
                if way == 0 { point.0 = now as f32 } else { point.1 = now as f32 }
            }
        }
        let mut first = 0;
        for end in ends {
            let contour: Vec<(Point, bool)> = (first..=end).map(|index| (place(points[index]), flags[index] & ON != 0)).collect();
            first = end + 1;
            round(&contour, line);
        }
    }
}

fn between(from: Point, to: Point) -> Point {
    ((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0)
}

/// Go around a closed edge. Points that aren't on it pull it their way, and
/// between two such it goes through the middle.
fn round(contour: &[(Point, bool)], line: &mut dyn FnMut(Point, Point)) {
    let count = contour.len();
    if count < 2 {
        return;
    }
    let start = contour.iter().position(|(_, on)| *on);
    let begin = start.map_or_else(|| between(contour[0].0, contour[count - 1].0), |at| contour[at].0);
    let after = start.map_or(0, |at| at + 1);
    let (mut now, mut pull) = (begin, None);
    let mut bend = |from: Point, pull: Point, to: Point| {
        const STEPS: i32 = 6;
        let mut last = from;
        for step in 1..=STEPS {
            let part = step as f32 / STEPS as f32;
            let one = |from: f32, pull: f32, to: f32| (1.0 - part).powi(2) * from + 2.0 * part * (1.0 - part) * pull + part * part * to;
            let next = (one(from.0, pull.0, to.0), one(from.1, pull.1, to.1));
            line(last, next);
            last = next;
        }
    };
    let rest = (0..count).map(|index| contour[(after + index) % count]).take(if start.is_some() { count - 1 } else { count });
    for (point, on) in rest.chain([(begin, true)]) {
        match (pull, on) {
            (None, true) => bend(now, between(now, point), point),
            (Some(by), true) => bend(now, by, point),
            (None, false) => {
                pull = Some(point);
                continue;
            }
            (Some(by), false) => {
                let middle = between(by, point);
                bend(now, by, middle);
                (now, pull) = (middle, Some(point));
                continue;
            }
        }
        (now, pull) = (point, None);
    }
}

/// A letter as pixels: how much of each it covers, from 0 to 255.
struct Letter {
    left: i32,
    top: i32,
    width: usize,
    covers: Vec<u8>,
}

/// Fills what lines go around. For each pixel it keeps how much more is
/// covered from there to the right than before it.
struct Filler {
    width: usize,
    height: usize,
    steps: Vec<f32>,
}

impl Filler {
    fn line(&mut self, from: Point, to: Point) {
        if from.1 == to.1 {
            return;
        }
        let (way, from, to) = if from.1 < to.1 { (1.0, from, to) } else { (-1.0, to, from) };
        let slope = (to.0 - from.0) / (to.1 - from.1);
        for row in from.1.max(0.0) as usize..(to.1.ceil().max(0.0) as usize).min(self.height) {
            let (top, bottom) = (from.1.max(row as f32), to.1.min(row as f32 + 1.0));
            if bottom <= top {
                continue;
            }
            let at = |y: f32| (from.0 + (y - from.1) * slope).clamp(0.0, self.width as f32 - 2.0);
            let (one, other) = (at(top), at(bottom));
            let (left, right) = (one.min(other), one.max(other));
            // Each column that it crosses has its share of the height.
            let (first, last) = (left as usize, (right.ceil() as usize).max(left as usize + 1));
            for column in first..last {
                let (start, end) = (left.max(column as f32), right.min(column as f32 + 1.0));
                let share = if right > left { (end - start) / (right - left) } else { 1.0 };
                let high = way * (bottom - top) * share;
                // Of this pixel only what's right of the line is covered.
                let inside = column as f32 + 1.0 - (start + end) / 2.0;
                let steps = &mut self.steps[row * self.width + column..][..2];
                steps[0] += high * inside;
                steps[1] += high * (1.0 - inside);
            }
        }
    }

    fn covers(&self) -> Vec<u8> {
        self.steps.chunks(self.width).flat_map(|row| {
            row.iter().scan(0.0f32, |sum, step| {
                *sum += step;
                Some((sum.abs().min(1.0) * 255.0 + 0.5) as u8)
            })
        }).collect()
    }
}

fn draw(font: &Font, glyph: usize, size: f32, shift: f32) -> Letter {
    let scale = size / font.units;
    let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    let mut lines = Vec::new();
    font.lines(glyph, &|(x, y)| (x * scale + shift, -y * scale), &mut |from, to| {
        for (x, y) in [from, to] {
            (left, top, right, bottom) = (left.min(x), top.min(y), right.max(x), bottom.max(y));
        }
        lines.push((from, to));
    }, 0);
    if lines.is_empty() {
        return Letter { left: 0, top: 0, width: 1, covers: Vec::new() };
    }
    let (left, top) = (left.floor(), top.floor());
    // (Two more, for what a line at the edge says of the next pixel.)
    let (width, height) = ((right.ceil() - left) as usize + 2, (bottom.ceil() - top) as usize);
    let mut filler = Filler { width, height, steps: vec![0.0; width * height] };
    for (from, to) in lines {
        filler.line((from.0 - left, from.1 - top), (to.0 - left, to.1 - top));
    }
    Letter { left: left as i32, top: top as i32, width, covers: filler.covers() }
}

/// Letters begin at a quarter of a pixel, so that they aren't unevenly apart.
const PARTS: f32 = 4.0;

#[derive(Default)]
struct Letters {
    fonts: HashMap<Face, Font>,
    drawn: HashMap<(Face, u32, usize, u8), Rc<Letter>>,
}

impl Letters {
    fn font(&mut self, face: Face) -> Font {
        *self.fonts.entry(face).or_insert_with(|| {
            Font::read(match face {
                Face::Regular => REGULAR,
                Face::Semibold => SEMIBOLD,
                Face::Mono => MONO,
                Face::MonoBold => MONO_BOLD,
            })
        })
    }

    fn letter(&mut self, style: Style, glyph: usize, part: u8) -> Rc<Letter> {
        // (Far more than there are in use at a time.)
        const MOST: usize = 4096;
        let font = self.font(style.face);
        if self.drawn.len() >= MOST {
            self.drawn.clear();
        }
        let drawn = self.drawn.entry((style.face, style.size, glyph, part));
        drawn.or_insert_with(|| Rc::new(draw(&font, glyph, style.size as f32 / 100.0, part as f32 / PARTS))).clone()
    }
}

thread_local!(static LETTERS: RefCell<Letters> = RefCell::default());

/// How wide `text` is.
pub fn width(text: &str, style: Style) -> i32 {
    LETTERS.with_borrow_mut(|letters| {
        let font = letters.font(style.face);
        let sum: f32 = text.chars().map(|character| font.width(font.glyph(character))).sum();
        (sum * style.size as f32 / 100.0).ceil() as i32
    })
}

/// How wide each letter is, for those who ask often.
#[derive(Clone)]
pub struct Ruler {
    style: Style,
    usual: [f32; 128],
}

impl Ruler {
    pub fn new(style: Style) -> Ruler {
        let mut ruler = Ruler { style, usual: [0.0; 128] };
        ruler.usual = std::array::from_fn(|at| ruler.measure(at as u8 as char));
        ruler
    }

    fn measure(&self, letter: char) -> f32 {
        LETTERS.with_borrow_mut(|letters| {
            let font = letters.font(self.style.face);
            font.width(font.glyph(letter)) * self.style.size as f32 / 100.0
        })
    }

    pub fn width(&self, letter: char) -> f32 {
        self.usual.get(letter as usize).copied().unwrap_or_else(|| self.measure(letter))
    }
}

/// `text`, or as much of its start as there's room for.
pub fn shortened(text: &str, style: Style, room: i32) -> String {
    if width(text, style) <= room {
        return text.to_string();
    }
    let mut short: String = text.to_string();
    while short.pop().is_some() {
        let with_dots = format!("{}…", short.trim_end());
        if !short.is_empty() && width(&with_dots, style) <= room {
            return with_dots;
        }
    }
    String::new()
}

fn put(to: &mut Picture, letter: &Letter, x: i32, y: i32, colour: u32, clip: Area) {
    for (row, line) in letter.covers.chunks(letter.width).enumerate() {
        let y = y + letter.top + row as i32;
        for (column, &much) in line.iter().enumerate().filter(|(_, much)| **much > 0) {
            let x = x + letter.left + column as i32;
            if clip.has(x, y) {
                to.tint(x, y, colour, much as u32);
            }
        }
    }
}

/// Write `text` in a line whose top left corner is (`x`, `y`): what's in
/// `clip` of it.
pub fn write(to: &mut Picture, x: i32, y: i32, text: &str, style: Style, colour: u32, clip: Area) {
    write_on(to, (x, y), 0.0, text, style, colour, clip);
}

/// The same, but it begins `at` so far into the line.
pub fn write_on(to: &mut Picture, (x, y): (i32, i32), mut at: f32, text: &str, style: Style, colour: u32, clip: Area) {
    LETTERS.with_borrow_mut(|letters| {
        let font = letters.font(style.face);
        let size = style.size as f32 / 100.0;
        let base = y + ((style.line as f32 - (font.up + font.down) * size) / 2.0 + font.up * size).round() as i32;
        for character in text.chars() {
            let glyph = font.glyph(character);
            let quarters = (at * PARTS).round() as i32;
            at += font.width(glyph) * size;
            // (No letter reaches farther than twice its size.)
            let left = x + quarters.div_euclid(PARTS as i32);
            let reach = 2 * size as i32;
            if left > clip.right + reach {
                break;
            }
            if left >= clip.left - reach {
                let letter = letters.letter(style, glyph, quarters.rem_euclid(PARTS as i32) as u8);
                put(to, &letter, left, base, colour, clip);
            }
        }
    });
}

/// Write it in the middle of `area`.
pub fn write_in(to: &mut Picture, area: Area, text: &str, style: Style, colour: u32, clip: Area) {
    let (left, top) = (area.left + (area.width() - width(text, style)) / 2, area.top + (area.height() - style.line) / 2);
    write(to, left, top, text, style, colour, clip);
}

/// A character of the terminal, in its cell at (`x`, `y`). What has to meet
/// its neighbours, such as the lines of boxes, comes from the console's font,
/// which is made for cells of this size, and so does what the other lacks.
pub fn write_cell(to: &mut Picture, x: i32, y: i32, character: char, bold: bool, colour: u32) {
    let style = if bold { CELL_BOLD } else { CELL };
    let done = !('\u{2500}'..'\u{25A0}').contains(&character) && LETTERS.with_borrow_mut(|letters| {
        let font = letters.font(style.face);
        let glyph = font.glyph(character);
        if glyph == 0 {
            return false;
        }
        let letter = letters.letter(style, glyph, 0);
        put(to, &letter, x, y + 13, colour, Area::new(x, y, LETTER_WIDTH, LETTER_HEIGHT));
        true
    });
    if !done {
        to.letter(x, y, character, colour);
    }
}

#[test]
fn reads_every_glyph() {
    for face in [Face::Regular, Face::Semibold, Face::Mono, Face::MonoBold] {
        let font = LETTERS.with_borrow_mut(|letters| letters.font(face));
        for glyph in 0..font.glyphs {
            let letter = draw(&font, glyph, 14.0, 0.25);
            // Nothing leaks out of a letter to the right.
            assert!(letter.covers.chunks(letter.width).all(|row| row[letter.width - 1] == 0), "{face:?} {glyph}");
        }
        assert!(('!'..='~').all(|character| font.glyph(character) != 0));
        assert_eq!((font.glyph('\u{E000}'), font.glyph('😀')), (0, 0));
    }
}

#[test]
fn fills_what_it_should() {
    // A square of 2 by 2 that begins at a quarter: 4 pixels' worth.
    let mut filler = Filler { width: 6, height: 4, steps: vec![0.0; 24] };
    let corners = [(1.25, 0.5), (3.25, 0.5), (3.25, 2.5), (1.25, 2.5)];
    (0..4).for_each(|at| filler.line(corners[at], corners[(at + 1) % 4]));
    let covers = filler.covers();
    assert_eq!(covers[6..12], [0, 191, 255, 64, 0, 0]);
    assert!(covers.iter().map(|much| *much as i32).sum::<i32>().abs_diff(4 * 255) <= 3);
}

#[test]
fn letters_are_as_wide_as_cells() {
    assert_eq!(width("0123456789", CELL), LETTER_WIDTH * 10);
    assert_eq!(width("", BODY), 0);
    assert_eq!(shortened("Terminal", BODY, 200), "Terminal");
    let short = shortened("A rather long title", BODY, 80);
    assert!(short.ends_with('…') && width(&short, BODY) <= 80);
    assert_eq!(shortened("Terminal", BODY, 3), "");
}
