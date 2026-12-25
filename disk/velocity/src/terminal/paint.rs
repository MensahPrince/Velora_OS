//! A terminal's screen as a picture.

use super::{BOLD, Cell, Colour, DIM, HIDDEN, REVERSE, SECOND_HALF, STRUCK, Shape, Style, Terminal, UNDERLINE};
use crate::font::write_cell;
use crate::picture::{Area, LETTER_HEIGHT, LETTER_WIDTH, Picture, mix};
use crate::style::{TERMINAL_CHOSEN, TERMINAL_WORDS};

/// What's left free around the characters.
pub const MARGIN: i32 = 6;
pub const LETTERS: u32 = TERMINAL_WORDS;
pub const BEHIND: u32 = crate::style::TERMINAL;
const CURSOR: u32 = 0xB8C4FF;

/// The first 16 of the 256 colours.
const FIRST: [u32; 16] = [
    0x2A2A30, 0xFF6B62, 0x5FD068, 0xF5C04A, 0x5AA5FF, 0xC792EA, 0x4FC9D0, 0xD0D0D6,
    0x6C6C76, 0xFF8F87, 0x86E08C, 0xFFD479, 0x86BEFF, 0xDDB3F7, 0x82E0E5, 0xFFFFFF,
];

fn pixel(colour: Colour, usual: u32) -> u32 {
    match colour {
        Colour::Default => usual,
        Colour::Exact(exact) => exact,
        Colour::Number(number @ ..16) => FIRST[number as usize],
        // A cube of 6 by 6 by 6, and then greys, as xterm has them.
        Colour::Number(number @ 16..232) => {
            let step = |part: u8| if part == 0 { 0 } else { 55 + 40 * part as u32 };
            let at = number - 16;
            step(at / 36) << 16 | step(at / 6 % 6) << 8 | step(at % 6)
        }
        Colour::Number(number) => (8 + 10 * (number as u32 - 232)) * 0x10101,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    None,
    /// The cursor, in a window that isn't in front.
    Outline,
    Cursor(Shape),
}

/// Knows what a picture shows, so that only what's new is drawn.
#[derive(Default)]
pub struct Painter {
    shown: Vec<Option<(Cell, Mark)>>,
    size: (usize, usize),
}

/// How many characters fit in a picture of this size.
pub fn fits(width: usize, height: usize) -> (usize, usize) {
    let count = |size: usize, letter: i32| (size.saturating_sub(MARGIN as usize * 2) / letter as usize).max(1);
    (count(width, LETTER_WIDTH), count(height, LETTER_HEIGHT))
}

impl Painter {
    /// The picture is another one: everything has to be drawn.
    pub fn forget(&mut self) {
        self.size = (0, 0);
    }

    /// Bring `picture` up to date. Which part of it changed.
    pub fn paint(&mut self, picture: &mut Picture, terminal: &Terminal, in_front: bool) -> Area {
        let (width, height) = terminal.size();
        let mut changed = Area::NONE;
        if self.size != (width, height) {
            self.size = (width, height);
            self.shown = vec![None; width * height];
            picture.fill(picture.whole(), BEHIND);
            changed = picture.whole();
        }
        let cursor = terminal.cursor();
        for row in 0..height {
            let chosen = terminal.chosen_in(row);
            for column in 0..width {
                let mut cell = terminal.cell(row, column);
                if chosen.contains(&column) {
                    let marks = cell.style.marks & !(REVERSE | DIM);
                    cell.style = Style { letters: Colour::Exact(TERMINAL_WORDS), behind: Colour::Exact(TERMINAL_CHOSEN), marks };
                }
                let mark = match cursor {
                    Some((at, across, shape)) if (at, across) == (row, column) => if in_front { Mark::Cursor(shape) } else { Mark::Outline },
                    _ => Mark::None,
                };
                let shown = &mut self.shown[row * width + column];
                if *shown != Some((cell, mark)) {
                    *shown = Some((cell, mark));
                    changed = changed.with(draw(picture, row, column, cell, mark));
                }
            }
        }
        changed
    }
}

fn draw(picture: &mut Picture, row: usize, column: usize, cell: Cell, mark: Mark) -> Area {
    let area = Area::new(MARGIN + column as i32 * LETTER_WIDTH, MARGIN + row as i32 * LETTER_HEIGHT, LETTER_WIDTH, LETTER_HEIGHT);
    let (style, marks) = (cell.style, cell.style.marks);
    // Bold ones of the first eight colours are the brighter eight.
    let letters = match style.letters {
        Colour::Number(number @ ..8) if marks & BOLD != 0 => Colour::Number(number + 8),
        Colour::Default if marks & BOLD != 0 => Colour::Exact(0xFFFFFF),
        other => other,
    };
    let (mut letters, mut behind) = (pixel(letters, LETTERS), pixel(style.behind, BEHIND));
    if marks & DIM != 0 {
        letters = mix(letters, behind, 110);
    }
    if marks & REVERSE != 0 {
        (letters, behind) = (behind, letters);
    }
    if mark == Mark::Cursor(Shape::Block) {
        (letters, behind) = (BEHIND, CURSOR);
    }
    picture.fill(area, behind);
    if marks & HIDDEN == 0 && !matches!(cell.character, ' ' | SECOND_HALF) {
        write_cell(picture, area.left, area.top, cell.character, marks & BOLD != 0, letters);
    }
    let line = |from: i32, high: i32| Area { top: area.top + from, bottom: area.top + from + high, ..area };
    if marks & UNDERLINE != 0 {
        picture.fill(line(LETTER_HEIGHT - 2, 1), letters);
    }
    if marks & STRUCK != 0 {
        picture.fill(line(LETTER_HEIGHT / 2, 1), letters);
    }
    match mark {
        Mark::Cursor(Shape::Under) => picture.fill(line(LETTER_HEIGHT - 2, 2), CURSOR),
        Mark::Cursor(Shape::Bar) => picture.fill(Area { right: area.left + 2, ..area }, CURSOR),
        Mark::Outline => {
            for side in [line(0, 1), line(LETTER_HEIGHT - 1, 1), Area { right: area.left + 1, ..area }, Area { left: area.right - 1, ..area }] {
                picture.fill(side, CURSOR);
            }
        }
        _ => {}
    }
    area
}
