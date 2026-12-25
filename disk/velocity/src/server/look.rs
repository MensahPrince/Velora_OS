//! How it looks: the background, and the frames around windows. (The bar and
//! the menu are in `bar`.)

pub use crate::picture::mix;
use crate::picture::{Area, LETTER_HEIGHT, LETTER_WIDTH, Picture};

/// How high the bar above a window is.
pub const TITLE: i32 = 30;
/// How round the corners are.
const ROUND: i32 = 10;
/// How far a window's shadow goes, and how much further down.
const SHADOW: i32 = 28;
const SHADOW_DOWN: i32 = 8;

const BAR: u32 = 0x2C2C31;
const BAR_BEHIND: u32 = 0x232327;
const WORDS: u32 = 0xE6E6EA;
const WORDS_BEHIND: u32 = 0x85858C;
/// The thin line around a window.
const EDGE: u32 = 0xFFFFFF;
const EDGE_SEEN: u32 = 28;
const EMPTY: u32 = 0x1C1C1F;

/// To close, to put away, and to make as large as the screen.
pub const BUTTONS: usize = 3;
const BUTTON_COLOURS: [u32; BUTTONS] = [0xFF5F57, 0xFEBC2E, 0x28C840];
const BUTTON_BEHIND: u32 = 0x4A4A50;
const BUTTON_ROUND: f32 = 6.0;
const SIGNS: [[&str; 6]; BUTTONS] = [
    ["#    #", " #  # ", "  ##  ", "  ##  ", " #  # ", "#    #"],
    ["      ", "      ", "######", "######", "      ", "      "],
    ["  ##  ", "  ##  ", "######", "######", "  ##  ", "  ##  "],
];

/// The middle of button `which`, from the window's corner.
fn button(which: usize) -> (i32, i32) {
    (19 + 20 * which as i32, TITLE / 2)
}

/// The button at (`x`, `y`) from the window's corner.
pub fn button_at(x: i32, y: i32) -> Option<usize> {
    (0..BUTTONS).find(|&which| {
        let (middle, down) = button(which);
        (x - middle).pow(2) + (y - down).pow(2) <= 81
    })
}

/// What's drawn for a window.
pub struct Frame<'a> {
    /// All of it, with its bar.
    pub outer: Area,
    pub bar: bool,
    /// Without corners and shadow, as it fills the screen.
    pub filling: bool,
    pub title: &'a str,
    pub in_front: bool,
    /// The pointer is over the buttons, and one is pressed.
    pub buttons_show: bool,
    pub pressed: Option<usize>,
    /// What the program drew, whether one can see through it, and which part
    /// of it is the window.
    pub inside: &'a Picture,
    pub clear: bool,
    pub from: (i32, i32),
}

/// Everything that a window at `outer` changes on the screen.
pub fn reach(outer: Area) -> Area {
    let far = outer.grown(SHADOW);
    Area { bottom: far.bottom + SHADOW_DOWN, ..far }
}

/// How much of the pixel at (`x`, `y`) is in `area` with round corners, from
/// 0 to 1.
fn covered(area: Area, round: i32, x: i32, y: i32) -> f32 {
    let far = |at: i32, low: i32, high: i32| {
        let at = at as f32 + 0.5;
        ((low + round) as f32 - at).max(at - (high - round) as f32)
    };
    let (across, down) = (far(x, area.left, area.right), far(y, area.top, area.bottom));
    if across <= 0.0 || down <= 0.0 {
        return area.has(x, y) as u32 as f32;
    }
    (round as f32 + 0.5 - across.hypot(down)).clamp(0.0, 1.0)
}

pub fn draw_shadow(to: &mut Picture, outer: Area, in_front: bool, clip: Area) {
    let dark = if in_front { 120.0 } else { 70.0 };
    let strength = |far: f32| {
        let left = (1.0 - far / SHADOW as f32).max(0.0);
        (dark * left * left) as u32
    };
    let table: [u32; SHADOW as usize + 1] = std::array::from_fn(|far| strength(far as f32));
    let area = outer.moved(0, SHADOW_DOWN);
    let hidden = Area { left: outer.left + ROUND, right: outer.right - ROUND, ..outer };
    let clip = clip.within(reach(outer));
    for y in clip.top..clip.bottom {
        let down = (area.top - y).max(y + 1 - area.bottom).max(0);
        let line = &mut to.line_mut(y as usize)[..];
        let mut x = clip.left;
        while x < clip.right {
            if hidden.has(x, y) {
                x = hidden.right;
                continue;
            }
            let across = (area.left - x).max(x + 1 - area.right).max(0);
            let much = if across == 0 || down == 0 {
                table[(across + down).min(SHADOW) as usize]
            } else {
                strength((across as f32).hypot(down as f32))
            };
            if much > 0 {
                line[x as usize] = mix(line[x as usize], 0, much);
            }
            x += 1;
        }
    }
}

/// Draw what's in `clip` of a window.
pub fn draw_window(to: &mut Picture, frame: &Frame, clip: Area) {
    let clip = clip.within(to.whole());
    let outer = frame.outer;
    if !frame.filling {
        draw_shadow(to, outer, frame.in_front, clip);
    }
    let clip = clip.within(outer);
    let round = if frame.filling { 0 } else { ROUND };
    let bar_end = outer.top + if frame.bar { TITLE } else { 0 };
    let bar = if frame.in_front { BAR } else { BAR_BEHIND };
    for y in clip.top..clip.bottom {
        // The line as it would be without corners.
        let (from, columns) = ((y - bar_end + frame.from.1) as usize, clip.left..clip.right);
        let corner = y < outer.top + round || y >= outer.bottom - round;
        let inside = (y >= bar_end && from < frame.inside.height).then(|| frame.inside.line(from));
        let line = to.line_mut(y as usize);
        let colour = |x: i32, behind: u32| {
            if y < bar_end {
                return bar;
            }
            match inside.and_then(|inside| inside.get((x - outer.left + frame.from.0) as usize)) {
                None => EMPTY,
                Some(&pixel) if !frame.clear || pixel >> 24 == 255 => pixel & 0xFFFFFF,
                // (It has been multiplied by how much it hides already.)
                Some(&pixel) => {
                    let through = 255 - (pixel >> 24);
                    let part = |shift: u32| ((pixel >> shift & 0xFF) + (behind >> shift & 0xFF) * through / 255).min(255) << shift;
                    part(16) | part(8) | part(0)
                }
            }
        };
        // What's in the middle needs no thought.
        let plain = if corner || frame.clear || y < bar_end { clip.right..clip.right } else {
            let end = outer.left - frame.from.0 + inside.map_or(0, |inside| inside.len() as i32);
            (outer.left + 1).max(clip.left)..(outer.right - 1).min(clip.right).min(end)
        };
        if let Some(inside) = inside
            && !plain.is_empty()
        {
            let from = (plain.start - outer.left + frame.from.0) as usize;
            line[plain.start as usize..plain.end as usize].copy_from_slice(&inside[from..from + plain.len()]);
        }
        let mut x = columns.start;
        while x < columns.end {
            if plain.contains(&x) {
                x = plain.end;
                continue;
            }
            let behind = line[x as usize];
            let mut pixel = colour(x, behind);
            if !frame.filling {
                let inner = covered(outer.grown(-1), round - 1, x, y);
                if inner < 1.0 {
                    pixel = mix(pixel, EDGE, (EDGE_SEEN as f32 * (1.0 - inner)) as u32);
                    pixel = mix(behind, pixel, (covered(outer, round, x, y) * 255.0) as u32);
                }
            }
            line[x as usize] = pixel;
            x += 1;
        }
    }
    if frame.bar {
        draw_bar(to, frame, clip.within(Area { bottom: bar_end, ..outer }));
    }
}

fn draw_bar(to: &mut Picture, frame: &Frame, clip: Area) {
    if clip.is_empty() {
        return;
    }
    let outer = frame.outer;
    for which in 0..BUTTONS {
        let (x, y) = button(which);
        let (x, y) = (outer.left + x, outer.top + y);
        let mut colour = if frame.in_front || frame.buttons_show { BUTTON_COLOURS[which] } else { BUTTON_BEHIND };
        if frame.pressed == Some(which) {
            colour = mix(colour, 0, 80);
        }
        draw_disc(to, x, y, BUTTON_ROUND, colour, clip);
        if frame.buttons_show {
            for (row, line) in SIGNS[which].iter().enumerate() {
                for (column, _) in line.bytes().enumerate().filter(|(_, dot)| *dot == b'#') {
                    let (x, y) = (x - 3 + column as i32, y - 3 + row as i32);
                    if clip.has(x, y) {
                        to.tint(x, y, 0, 130);
                    }
                }
            }
        }
    }
    // In the middle, unless that's where the buttons are.
    let first = outer.left + button(BUTTONS - 1).0 + 18;
    let title = shortened(frame.title, (outer.right - 12 - first) / LETTER_WIDTH);
    let width = title.chars().count() as i32 * LETTER_WIDTH;
    let left = ((outer.left + outer.right - width) / 2).max(first);
    let colour = if frame.in_front { WORDS } else { WORDS_BEHIND };
    to.text_within(left, outer.top + (TITLE - LETTER_HEIGHT) / 2, &title, colour, clip);
}

pub fn shortened(text: &str, most: i32) -> String {
    let most = most.max(0) as usize;
    if text.chars().count() <= most {
        return text.to_string();
    }
    if most < 3 {
        return String::new();
    }
    text.chars().take(most - 2).chain("..".chars()).collect()
}

/// A disc around the corner where the pixel (`x`, `y`) begins.
fn draw_disc(to: &mut Picture, x: i32, y: i32, round: f32, colour: u32, clip: Area) {
    let far = round.ceil() as i32 + 1;
    let area = Area::new(x - far, y - far, far * 2, far * 2).within(clip);
    for at_y in area.top..area.bottom {
        for at_x in area.left..area.right {
            let away = ((at_x - x) as f32 + 0.5).hypot((at_y - y) as f32 + 0.5);
            to.tint(at_x, at_y, colour, ((round + 0.5 - away).clamp(0.0, 1.0) * 255.0) as u32);
        }
    }
}

/// `much` of `colour` in `area`, with round corners.
pub fn draw_panel(to: &mut Picture, area: Area, round: i32, colour: u32, much: u32, clip: Area) {
    let clip = clip.within(area).within(to.whole());
    for y in clip.top..clip.bottom {
        for x in clip.left..clip.right {
            to.tint(x, y, colour, (covered(area, round, x, y) * much as f32) as u32);
        }
    }
}

/// How much of Velora's V is at a place: across and down it goes from -1 to
/// 1, and `sharp` is how many pixels that 1 is.
pub fn part_of_mark(across: f32, down: f32, sharp: f32) -> f32 {
    // Two strokes, which meet at the bottom.
    let middle = (1.0 - down) / 2.0 * 0.76;
    let away = (across.abs() - middle).abs() - 0.24;
    let ends = down.abs() - 1.0;
    (0.5 - away.max(ends) * sharp).clamp(0.0, 1.0)
}

/// For each of `settings::BACKGROUNDS`: the colour at the top and the bottom,
/// and of the light on it.
const SKIES: [[u32; 3]; crate::settings::BACKGROUNDS.len()] = [
    [0x18204A, 0x5A3F73, 0xC06A8E],
    [0x080C1C, 0x14233F, 0x2B5C8A],
    [0x34466E, 0xC98A78, 0xFFD9A0],
    [0x0E2420, 0x24513F, 0x7DB46C],
    [0x241018, 0x6E2B22, 0xF08A3C],
    [0x1B1C20, 0x34363D, 0x6D7380],
];

/// Background `which`: a sky with a light low on the right, and Velora's V,
/// hardly to be seen.
pub fn background(width: usize, height: usize, which: usize) -> Picture {
    /// So that the steps between two colours don't show as stripes.
    const GRAIN: [[f32; 4]; 4] = [[0.0, 8.0, 2.0, 10.0], [12.0, 4.0, 14.0, 6.0], [3.0, 11.0, 1.0, 9.0], [15.0, 7.0, 13.0, 5.0]];
    let part = |colour: u32, shift: u32| (colour >> shift & 0xFF) as f32;
    let sky = SKIES[which % SKIES.len()].map(|colour| [part(colour, 16), part(colour, 8), part(colour, 0)]);
    let mut picture = Picture::new(width, height);
    let size = height as f32 * 0.3;
    for y in 0..height {
        let down = y as f32 / height as f32;
        let mark_down = (y as f32 - height as f32 * 0.52) / size;
        for (x, pixel) in picture.line_mut(y).iter_mut().enumerate() {
            let across = x as f32 / width as f32;
            let far = ((across - 0.82) * 1.1).hypot((down - 1.05) * 1.3);
            let light = (1.0 - far).max(0.0).powi(2) * 0.55;
            let mark = if mark_down.abs() < 1.1 { part_of_mark((x as f32 - width as f32 / 2.0) / size, mark_down, size) * (0.075 - 0.03 * mark_down) } else { 0.0 };
            let grain = (GRAIN[y % 4][x % 4] + 0.5) / 16.0;
            let mix = |at: usize| {
                let plain = sky[0][at] + (sky[1][at] - sky[0][at]) * down;
                let lit = plain + (sky[2][at] - plain) * light;
                (lit + (255.0 - lit) * mark + grain).min(255.0) as u32
            };
            *pixel = mix(0) << 16 | mix(1) << 8 | mix(2);
        }
    }
    picture
}

/// Which way an edge can be pulled: as the numbers in `xdg_toplevel` have it.
pub const TOP: u32 = 1;
pub const BOTTOM: u32 = 2;
pub const LEFT: u32 = 4;
pub const RIGHT: u32 = 8;

/// Everything that the pointer at (`x`, `y`) may cover.
pub fn pointer_reach(x: i32, y: i32) -> Area {
    Area { left: x - 10, top: y - 10, right: x + 13, bottom: y + 20 }
}

/// The pointer: an arrow, or two if it's over an edge.
pub fn draw_pointer(to: &mut Picture, x: i32, y: i32, edges: u32, clip: Area) {
    let (across, down) = match edges {
        0 => {
            crate::picture::draw_arrow(to, x, y, clip);
            return;
        }
        LEFT | RIGHT => (1.0f32, 0.0f32),
        TOP | BOTTOM => (0.0, 1.0),
        edges if edges == TOP | LEFT || edges == BOTTOM | RIGHT => (0.7071, 0.7071),
        _ => (0.7071, -0.7071),
    };
    // A line with a head at both ends, turned.
    let area = pointer_reach(x, y).within(clip).within(to.whole());
    for at_y in area.top..area.bottom {
        for at_x in area.left..area.right {
            let (dx, dy) = ((at_x - x) as f32, (at_y - y) as f32);
            let along = (dx * across + dy * down).abs();
            let beside = (dy * across - dx * down).abs();
            // How far outside of the shape.
            let line = (beside - 1.0).max(along - 5.0);
            let head = (beside - (9.0 - along)).max(4.0 - along) * 0.8;
            let away = line.min(head);
            let part = |edge: f32| ((edge - away + 0.5).clamp(0.0, 1.0) * 255.0) as u32;
            to.tint(at_x, at_y, 0x101010, part(1.0));
            to.tint(at_x, at_y, 0xFFFFFF, part(0.0));
        }
    }
}
