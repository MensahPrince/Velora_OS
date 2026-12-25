//! How it looks: the background, and the frames around windows. (The bar and
//! the menu are in `bar`.)

use crate::font::{self, BODY, TITLE as TITLE_WORDS};
use crate::icon::{self, Icon, Sign};
use crate::picture::{Area, Picture, mix};
use crate::style::{Palette, ROUND_WINDOW as ROUND};

/// How high the bar above a window is.
pub const TITLE: i32 = 34;
/// How far a window's shadow goes, and how much further down.
const SHADOW: i32 = 28;
const SHADOW_DOWN: i32 = 8;

/// To close, to put away, and to make as large as the screen.
pub const BUTTONS: usize = 3;
pub const CLOSE: usize = 0;
pub const PUT_AWAY: usize = 1;
const COLOURS: [u32; BUTTONS] = [0xFF5F57, 0xFEBC2E, 0x28C840];
const ICONS: [&Icon; BUTTONS] = [&icon::CLOSE, &icon::MINUS, &icon::PLUS];
/// The middle of the first, how far apart they are, and how large.
const FIRST: i32 = 19;
const APART: i32 = 20;
const CIRCLE: i32 = 12;

/// The title is on a tab, whose ends lean as the strokes of Velora's V do. It
/// begins here, at the bottom.
const TAB: i32 = FIRST + APART * (BUTTONS as i32 - 1) + 16;
const SLANT: i32 = 13;
const SIGN: i32 = 20;
const SIGN_LEFT: i32 = TAB + SLANT + 4;

/// Where button `which` is, from the window's corner.
fn button(which: usize) -> Area {
    Area::new(FIRST + APART * which as i32 - CIRCLE / 2, (TITLE - CIRCLE) / 2, CIRCLE, CIRCLE)
}

/// The button at (`x`, `y`) from the window's corner. It can be hit around the
/// circle too, and the first one up to the corner, where the mouse stops when
/// the window fills the screen.
pub fn button_at(x: i32, y: i32) -> Option<usize> {
    if !(0..TITLE).contains(&y) || x < 0 {
        return None;
    }
    let which = (x - FIRST + APART / 2).max(0) / APART;
    (which < BUTTONS as i32).then_some(which as usize)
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
    pub sign: &'a Sign,
    pub palette: &'a Palette,
    /// The button that the pointer is on, and the one that's pressed.
    pub on: Option<usize>,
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

/// How dark the shadows of windows are, in front and behind.
pub const FRONT: f32 = 120.0;
const BEHIND: f32 = 70.0;

pub fn draw_shadow(to: &mut Picture, outer: Area, dark: f32, clip: Area) {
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
        draw_shadow(to, outer, if frame.in_front { FRONT } else { BEHIND }, clip);
    }
    let clip = clip.within(outer);
    let round = if frame.filling { 0 } else { ROUND };
    let bar_end = outer.top + if frame.bar { TITLE } else { 0 };
    let palette = frame.palette;
    let tab = if frame.in_front { palette.accent } else { palette.ground };
    let tab_end = (outer.left + tab_width(frame)) as f32;
    let bar = |x: i32, y: i32| {
        let lean = SLANT as f32 * ((y - outer.top) as f32 + 0.5) / TITLE as f32;
        let start = (outer.left + TAB + SLANT) as f32 - lean;
        let much = (tab_end - lean - x as f32).min(x as f32 + 1.0 - start);
        mix(palette.sunk, tab, (much.clamp(0.0, 1.0) * 255.0) as u32)
    };
    for y in clip.top..clip.bottom {
        // The line as it would be without corners.
        let (from, columns) = ((y - bar_end + frame.from.1) as usize, clip.left..clip.right);
        let corner = y < outer.top + round || y >= outer.bottom - round;
        let inside = (y >= bar_end && from < frame.inside.height).then(|| frame.inside.line(from));
        let line = to.line_mut(y as usize);
        let colour = |x: i32, behind: u32| {
            if y < bar_end {
                return bar(x, y);
            }
            match inside.and_then(|inside| inside.get((x - outer.left + frame.from.0) as usize)) {
                None => palette.ground,
                Some(&pixel) if !frame.clear || pixel >> 24 == 255 => pixel & 0xFFFFFF,
                Some(&pixel) => over(behind, pixel),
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
                    pixel = mix(pixel, palette.line.0, (palette.line.1 as f32 * (1.0 - inner)) as u32);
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

/// How much of the title there's room for.
fn title(frame: &Frame) -> String {
    let style = if frame.in_front { TITLE_WORDS } else { BODY };
    font::shortened(frame.title, style, frame.outer.width() - TITLE_LEFT - TITLE_RIGHT - BESIDE)
}

const TITLE_LEFT: i32 = SIGN_LEFT + SIGN + 8;
const TITLE_RIGHT: i32 = 12 + SLANT;
/// What's always left of the bar to pull at.
const BESIDE: i32 = 24;

/// Where the tab ends at the top. A window that's too narrow has none.
fn tab_width(frame: &Frame) -> i32 {
    let title = title(frame);
    let style = if frame.in_front { TITLE_WORDS } else { BODY };
    let words = if title.is_empty() { 0 } else { 8 + font::width(&title, style) };
    let width = SIGN_LEFT + SIGN + words + TITLE_RIGHT;
    if width <= frame.outer.width() - BESIDE { width } else { 0 }
}

fn draw_bar(to: &mut Picture, frame: &Frame, clip: Area) {
    if clip.is_empty() {
        return;
    }
    let (outer, palette) = (frame.outer, frame.palette);
    // Behind, they're grey until the pointer comes; and then their signs show.
    let show = frame.on.is_some() || frame.pressed.is_some();
    for which in 0..BUTTONS {
        let area = button(which).moved(outer.left, outer.top);
        let colour = if frame.in_front || show { COLOURS[which] } else { mix(palette.sunk, palette.words, 60) };
        let colour = if frame.pressed == Some(which) { mix(colour, 0, 80) } else { colour };
        draw_panel(to, area, CIRCLE / 2, colour, 255, clip);
        if show {
            icon::draw(to, area.grown(-2), ICONS[which], mix(colour, 0, 170), clip);
        }
    }
    if tab_width(frame) == 0 {
        return;
    }
    frame.sign.draw(to, outer.left + SIGN_LEFT, outer.top + (TITLE - SIGN) / 2, SIGN, clip);
    let (style, colour) = if frame.in_front { (TITLE_WORDS, palette.on_accent) } else { (BODY, palette.faint) };
    font::write(to, outer.left + TITLE_LEFT, outer.top + (TITLE - style.line) / 2, &title(frame), style, colour, clip);
}

/// A program's `picture` at `area`, as it is. One may see through some of it.
pub fn draw_clear(to: &mut Picture, area: Area, picture: &Picture, clear: bool, clip: Area) {
    let clip = clip.within(area).within(to.whole()).within(picture.whole().moved(area.left, area.top));
    for y in clip.top..clip.bottom {
        let from = &picture.line((y - area.top) as usize)[(clip.left - area.left) as usize..];
        for (to, &pixel) in to.line_mut(y as usize)[clip.left as usize..clip.right as usize].iter_mut().zip(from) {
            *to = if clear { over(*to, pixel) } else { pixel & 0xFFFFFF };
        }
    }
}

/// A program's pixel in front of what's behind it. (It has been multiplied by
/// how much it hides already.)
fn over(behind: u32, pixel: u32) -> u32 {
    let through = 255 - (pixel >> 24);
    let part = |shift: u32| ((pixel >> shift & 0xFF) + (behind >> shift & 0xFF) * through / 255).min(255) << shift;
    part(16) | part(8) | part(0)
}

/// `picture`, with its corner at that of `area` and round corners.
pub fn draw_picture(to: &mut Picture, area: Area, round: i32, picture: &Picture, clip: Area) {
    let clip = clip.within(area).within(to.whole()).within(picture.whole().moved(area.left, area.top));
    for y in clip.top..clip.bottom {
        for x in clip.left..clip.right {
            let pixel = picture.line((y - area.top) as usize)[(x - area.left) as usize];
            to.tint(x, y, pixel, (covered(area, round, x, y) * 255.0) as u32);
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
