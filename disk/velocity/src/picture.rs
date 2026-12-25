//! Pictures in memory, and drawing on them.

/// From `left` and `top` up to, but without, `right` and `bottom`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Area {
    pub const NONE: Area = Area { left: 0, top: 0, right: 0, bottom: 0 };

    pub fn new(left: i32, top: i32, width: i32, height: i32) -> Area {
        Area { left, top, right: left + width, bottom: top + height }
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn has(&self, x: i32, y: i32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    /// With `margin` more on every side.
    pub fn grown(self, margin: i32) -> Area {
        Area { left: self.left - margin, top: self.top - margin, right: self.right + margin, bottom: self.bottom + margin }
    }

    pub fn moved(self, x: i32, y: i32) -> Area {
        Area { left: self.left + x, top: self.top + y, right: self.right + x, bottom: self.bottom + y }
    }

    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    /// The part of it that's in `other` too.
    pub fn within(self, other: Area) -> Area {
        let area = Area {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        if area.is_empty() { Area::NONE } else { area }
    }

    /// The smallest one that both are in.
    pub fn with(self, other: Area) -> Area {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Area {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// Pixels, each 0xRRGGBB. In a window's picture, what's above that is how much
/// of what's behind it is hidden, from 0 to 255.
#[derive(Clone)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pixels: Vec<u32>,
}

impl Picture {
    pub fn new(width: usize, height: usize) -> Picture {
        Picture { width, height, pixels: vec![0; width * height] }
    }

    pub fn line(&self, y: usize) -> &[u32] {
        &self.pixels[y * self.width..][..self.width]
    }

    pub fn line_mut(&mut self, y: usize) -> &mut [u32] {
        &mut self.pixels[y * self.width..][..self.width]
    }

    pub fn whole(&self) -> Area {
        Area::new(0, 0, self.width as i32, self.height as i32)
    }

    pub fn set(&mut self, x: i32, y: i32, colour: u32) {
        if (0..self.width as i32).contains(&x) && (0..self.height as i32).contains(&y) {
            self.pixels[y as usize * self.width + x as usize] = colour;
        }
    }

    pub fn fill(&mut self, area: Area, colour: u32) {
        let area = area.within(self.whole());
        for y in area.top..area.bottom {
            self.line_mut(y as usize)[area.left as usize..area.right as usize].fill(colour);
        }
    }

    /// Have `colour` over it there, hiding `much` of it, from 0 to 255.
    pub fn tint(&mut self, x: i32, y: i32, colour: u32, much: u32) {
        if (0..self.width as i32).contains(&x) && (0..self.height as i32).contains(&y) {
            let pixel = &mut self.pixels[y as usize * self.width + x as usize];
            *pixel = mix(*pixel, colour, much);
        }
    }

    /// Copy `area` from the same place in `other`, which is as big.
    pub fn copy(&mut self, other: &Picture, area: Area) {
        assert_eq!((self.width, self.height), (other.width, other.height));
        let area = area.within(self.whole());
        for y in area.top as usize..area.bottom as usize {
            let columns = area.left as usize..area.right as usize;
            self.line_mut(y)[columns.clone()].copy_from_slice(&other.line(y)[columns]);
        }
    }

    /// A disc around (`x`, `y`). Where it is.
    pub fn disc(&mut self, x: i32, y: i32, radius: i32, colour: u32) -> Area {
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= radius * radius {
                    self.set(x + dx, y + dy, colour);
                }
            }
        }
        Area::new(x - radius, y - radius, radius * 2 + 1, radius * 2 + 1)
    }

    /// `text` with its top left corner at (`x`, `y`). Where it is.
    pub fn text(&mut self, x: i32, y: i32, text: &str, colour: u32) -> Area {
        self.text_within(x, y, text, colour, self.whole())
    }

    /// The same, but only what's in `clip` of it.
    pub fn text_within(&mut self, x: i32, y: i32, text: &str, colour: u32, clip: Area) -> Area {
        let mut at = x;
        for character in text.chars() {
            self.letter_within(at, y, character, colour, clip);
            at += LETTER_WIDTH;
        }
        Area::new(x, y, at - x, LETTER_HEIGHT)
    }

    pub fn letter(&mut self, x: i32, y: i32, character: char, colour: u32) {
        self.letter_within(x, y, character, colour, self.whole());
    }

    fn letter_within(&mut self, x: i32, y: i32, character: char, colour: u32, clip: Area) {
        for (row, bits) in glyph(character).enumerate() {
            for column in 0..LETTER_WIDTH {
                if bits & 0x8000 >> column != 0 && clip.has(x + column, y + row as i32) {
                    self.set(x + column, y + row as i32, colour);
                }
            }
        }
    }
}

/// `much` of `above` over `below`, from 0 to 255.
pub fn mix(below: u32, above: u32, much: u32) -> u32 {
    let part = |shift: u32| {
        let sum = (above >> shift & 0xFF) * much + (below >> shift & 0xFF) * (255 - much);
        (sum + 127) / 255 << shift
    };
    part(16) | part(8) | part(0)
}

pub const LETTER_WIDTH: i32 = 8;
pub const LETTER_HEIGHT: i32 = 16;

/// The console's font: see src/framebuffer.rs.
static FONT: &[u8] = include_bytes!("../../../font/spleen-8x16.font");

/// The rows of a character's picture, the leftmost pixel in the top bit.
fn glyph(character: char) -> impl Iterator<Item = u16> {
    let number = |index: usize| u16::from_le_bytes([FONT[index * 2], FONT[index * 2 + 1]]);
    let count = number(2) as usize; // after its width and height
    // (They're in order.)
    let find = |wanted: char| {
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = (low + high) / 2;
            if (number(3 + middle) as u32) < wanted as u32 { low = middle + 1 } else { high = middle }
        }
        (low < count && number(3 + low) as u32 == wanted as u32).then_some(low)
    };
    const UNKNOWN: char = '■';
    let index = find(character).or_else(|| find(UNKNOWN)).unwrap_or(0);
    let height = LETTER_HEIGHT as usize;
    (0..height).map(move |row| number(3 + count + index * height + row))
}

/// The pointer: `#` is its edge, `.` its inside.
const ARROW: [&str; 19] = [
    "#",
    "##",
    "#.#",
    "#..#",
    "#...#",
    "#....#",
    "#.....#",
    "#......#",
    "#.......#",
    "#........#",
    "#.........#",
    "#......#####",
    "#...#..#",
    "#..##..#",
    "#.#  #..#",
    "##   #..#",
    "#     #..#",
    "      #..#",
    "       ##",
];

/// Draw the pointer with its tip at (`x`, `y`). Where it is.
pub fn draw_pointer(picture: &mut Picture, x: i32, y: i32) -> Area {
    draw_arrow(picture, x, y, picture.whole())
}

/// The same, but only what's in `clip` of it.
pub fn draw_arrow(picture: &mut Picture, x: i32, y: i32, clip: Area) -> Area {
    for (row, line) in ARROW.iter().enumerate() {
        for (column, dot) in line.bytes().enumerate() {
            match dot {
                _ if !clip.has(x + column as i32, y + row as i32) => {}
                b'#' => picture.set(x + column as i32, y + row as i32, 0x101010),
                b'.' => picture.set(x + column as i32, y + row as i32, 0xFFFFFF),
                _ => {}
            }
        }
    }
    Area::new(x, y, 12, ARROW.len() as i32)
}
