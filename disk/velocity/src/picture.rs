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

    /// What's in `area`, as a picture of its own. Outside of this one it's black.
    pub fn part(&self, area: Area) -> Picture {
        let mut part = Picture::new(area.width().max(0) as usize, area.height().max(0) as usize);
        let there = area.within(self.whole());
        for y in there.top..there.bottom {
            let line = &self.line(y as usize)[there.left as usize..there.right as usize];
            part.line_mut((y - area.top) as usize)[(there.left - area.left) as usize..][..line.len()].copy_from_slice(line);
        }
        part
    }

    /// Blur it there. What's outside doesn't come in.
    pub fn soften(&mut self, area: Area, radius: usize) {
        let area = area.within(self.whole());
        if area.is_empty() || radius == 0 {
            return;
        }
        let (width, height) = (area.width() as usize, area.height() as usize);
        let (mut line, mut soft) = (vec![0; width.max(height)], vec![0; width.max(height)]);
        // (Twice looks as smooth as it needs to.)
        for _ in 0..2 {
            for y in area.top..area.bottom {
                let pixels = &mut self.line_mut(y as usize)[area.left as usize..area.right as usize];
                line[..width].copy_from_slice(pixels);
                average(&line[..width], pixels, radius);
            }
            for x in area.left as usize..area.right as usize {
                for y in 0..height {
                    line[y] = self.pixels[(area.top as usize + y) * self.width + x];
                }
                average(&line[..height], &mut soft[..height], radius);
                for y in 0..height {
                    self.pixels[(area.top as usize + y) * self.width + x] = soft[y];
                }
            }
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

/// Each is the average of those up to `radius` away from it.
fn average(from: &[u32], to: &mut [u32], radius: usize) {
    let part = |pixel: u32| [pixel >> 16 & 0xFF, pixel >> 8 & 0xFF, pixel & 0xFF];
    let mut sum = [0u32; 3];
    let mut count = 0;
    for &pixel in from.iter().take(radius) {
        (0..3).for_each(|which| sum[which] += part(pixel)[which]);
        count += 1;
    }
    for at in 0..from.len() {
        if let Some(&pixel) = from.get(at + radius) {
            (0..3).for_each(|which| sum[which] += part(pixel)[which]);
            count += 1;
        }
        let [red, green, blue] = sum.map(|sum| (sum + count / 2) / count);
        to[at] = red << 16 | green << 8 | blue;
        if at >= radius {
            (0..3).for_each(|which| sum[which] -= part(from[at - radius])[which]);
            count -= 1;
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

#[test]
fn softens() {
    let mut picture = Picture::new(40, 30);
    let whole = picture.whole();
    picture.fill(whole, 0x123456);
    picture.soften(whole, 12);
    assert!((0..30).all(|y| picture.line(y).iter().all(|&pixel| pixel == 0x123456)));
    picture.fill(Area::new(0, 0, 20, 30), 0xFFFFFF);
    let before = picture.clone();
    let area = Area::new(10, 5, 20, 20);
    picture.soften(area, 4);
    for y in 0..30 {
        for x in 0..40 {
            assert!(area.has(x, y) || picture.line(y as usize)[x as usize] == before.line(y as usize)[x as usize]);
        }
        let line = &picture.line(y as usize)[10..30];
        assert!(line.windows(2).all(|two| two[0] >= two[1]), "{line:X?}");
    }
    // Smaller than how far it goes, and beyond the edges.
    picture.soften(Area::new(38, 28, 90, 90), 50);
    picture.soften(Area::new(-5, 3, 6, 1), 50);
}
