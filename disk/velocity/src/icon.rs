//! Icons: lines with round ends, on a grid of 24 by 24. A program's sign is
//! its icon in white on a coloured square.

use crate::font::{self, TITLE};
use crate::picture::{Area, Picture};
use crate::server::look::draw_panel;
use crate::style::SIGNS;

pub struct Icon {
    lines: &'static [&'static [(f32, f32)]],
    /// The middle and the radius of each.
    circles: &'static [(f32, f32, f32)],
}

const FOLDER: Icon = Icon {
    lines: &[&[(5.0, 5.0), (9.0, 5.0), (11.0, 8.0), (19.0, 8.0), (20.6, 8.6), (21.0, 10.0), (21.0, 17.0), (20.4, 18.5), (19.0, 19.0), (5.0, 19.0), (3.6, 18.5), (3.0, 17.0), (3.0, 7.0), (3.6, 5.5), (5.0, 5.0)]],
    circles: &[],
};
const TERMINAL: Icon = Icon { lines: &[&[(5.0, 7.0), (10.0, 12.0), (5.0, 17.0)], &[(12.0, 17.0), (19.0, 17.0)]], circles: &[] };
const SETTINGS: Icon = Icon {
    lines: &[&[(4.0, 8.0), (13.4, 8.0)], &[(18.6, 8.0), (20.0, 8.0)], &[(4.0, 16.0), (5.4, 16.0)], &[(10.6, 16.0), (20.0, 16.0)]],
    circles: &[(16.0, 8.0, 2.6), (8.0, 16.0, 2.6)],
};
const PENCIL: Icon = Icon { lines: &[&[(4.0, 20.0), (5.0, 15.0), (16.0, 4.0), (20.0, 8.0), (9.0, 19.0), (4.0, 20.0)]], circles: &[] };
const NEOVIM: Icon = Icon { lines: &[&[(6.0, 19.0), (6.0, 5.0), (18.0, 19.0), (18.0, 5.0)]], circles: &[] };
const PULSE: Icon = Icon { lines: &[&[(3.0, 12.0), (7.0, 12.0), (10.0, 5.0), (14.0, 19.0), (17.0, 12.0), (21.0, 12.0)]], circles: &[] };
const COMPUTER: Icon = Icon { lines: &[&[(4.0, 5.0), (20.0, 5.0), (20.0, 16.0), (4.0, 16.0), (4.0, 5.0)], &[(9.0, 20.0), (15.0, 20.0)]], circles: &[] };
pub const SEARCH: Icon = Icon { lines: &[&[(15.0, 15.0), (20.0, 20.0)]], circles: &[(10.0, 10.0, 6.0)] };
pub const CLOSE: Icon = Icon { lines: &[&[(4.0, 4.0), (20.0, 20.0)], &[(20.0, 4.0), (4.0, 20.0)]], circles: &[] };
pub const PUT_AWAY: Icon = Icon { lines: &[&[(3.0, 18.0), (21.0, 18.0)]], circles: &[] };
pub const FILL: Icon = Icon { lines: &[&[(5.0, 3.0), (19.0, 3.0), (21.0, 5.0), (21.0, 19.0), (19.0, 21.0), (5.0, 21.0), (3.0, 19.0), (3.0, 5.0), (5.0, 3.0)]], circles: &[] };
pub const BOLT: Icon = Icon { lines: &[&[(13.0, 3.0), (6.0, 13.0), (12.0, 13.0), (11.0, 21.0), (18.0, 11.0), (12.0, 11.0), (13.0, 3.0)]], circles: &[] };

/// Those that a program's `.desktop` file can name with `Icon=`, and which of
/// `SIGNS` is behind them.
const NAMED: [(&str, Icon, usize); 7] = [
    ("folder", FOLDER, 0),
    ("terminal", TERMINAL, 1),
    ("settings", SETTINGS, 2),
    ("drawing", PENCIL, 3),
    ("nvim", NEOVIM, 4),
    ("activity", PULSE, 5),
    ("computer", COMPUTER, 6),
];

fn away_from_line((x, y): (f32, f32), from: (f32, f32), to: (f32, f32)) -> f32 {
    let (across, down) = (to.0 - from.0, to.1 - from.1);
    let along = (((x - from.0) * across + (y - from.1) * down) / (across * across + down * down).max(1e-6)).clamp(0.0, 1.0);
    (x - from.0 - across * along).hypot(y - from.1 - down * along)
}

/// Draw it in the square `area`.
pub fn draw(to: &mut Picture, area: Area, icon: &Icon, colour: u32, clip: Area) {
    let scale = area.width() as f32 / 24.0;
    // (Thinner lines than this would only look faint.)
    let half = (0.9 * scale).max(0.6);
    let clip = clip.within(area.grown(1)).within(to.whole());
    for y in clip.top..clip.bottom {
        for x in clip.left..clip.right {
            let at = ((x - area.left) as f32 + 0.5, (y - area.top) as f32 + 0.5);
            let at = (at.0 / scale, at.1 / scale);
            let lines = icon.lines.iter().flat_map(|line| line.windows(2)).map(|ends| away_from_line(at, ends[0], ends[1]));
            let circles = icon.circles.iter().map(|&(middle, down, radius)| ((at.0 - middle).hypot(at.1 - down) - radius).abs());
            let away = lines.chain(circles).fold(f32::MAX, f32::min) * scale;
            let much = (half + 0.5 - away).clamp(0.0, 1.0);
            if much > 0.0 {
                to.tint(x, y, colour, (much * 255.0) as u32);
            }
        }
    }
}

/// What a program is known by at a glance.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Sign {
    /// One of the names above. Without, or with another, it's the first letter
    /// of `name`.
    pub icon: String,
    pub name: String,
}

impl Sign {
    /// `size` by `size` pixels, with the corner at (`x`, `y`).
    pub fn draw(&self, to: &mut Picture, x: i32, y: i32, size: i32, clip: Area) {
        let area = Area::new(x, y, size, size);
        let named = NAMED.iter().find(|(name, ..)| *name == self.icon);
        let any = || self.name.bytes().fold(5381u32, |sum, byte| sum.wrapping_mul(33) ^ byte as u32) as usize % SIGNS.len();
        let colour = SIGNS[named.map_or_else(any, |(_, _, colour)| *colour)];
        draw_panel(to, area, size / 4, colour, 255, clip);
        match named {
            Some((_, icon, _)) => draw(to, area.grown(-(size * 3 / 20)), icon, 0xFFFFFF, clip.within(area)),
            None => {
                let letter: String = self.name.chars().next().into_iter().flat_map(char::to_uppercase).take(1).collect();
                font::write_in(to, area, &letter, TITLE, 0xFFFFFF, clip.within(area));
            }
        }
    }
}
