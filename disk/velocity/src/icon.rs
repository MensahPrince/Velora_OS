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
pub const POWER: Icon = Icon { lines: &[&[(12.0, 3.0), (12.0, 11.5)], &[(16.9, 6.7), (18.6, 8.5), (19.7, 10.7), (20.0, 13.2), (19.6, 15.6), (18.4, 17.8), (16.6, 19.5), (14.4, 20.6), (12.0, 21.0), (9.6, 20.6), (7.4, 19.5), (5.6, 17.8), (4.4, 15.6), (4.0, 13.2), (4.3, 10.7), (5.4, 8.5), (7.1, 6.7)]], circles: &[] };
const RESTART: Icon = Icon { lines: &[&[(18.9, 8.0), (19.9, 10.6), (19.9, 13.3), (19.0, 15.9), (17.3, 18.0), (14.9, 19.4), (12.3, 20.0), (9.6, 19.6), (7.1, 18.3), (5.3, 16.3), (4.2, 13.8), (4.1, 11.1), (4.8, 8.5), (6.4, 6.3), (8.7, 4.7), (11.3, 4.0), (14.1, 4.3)], &[(14.2, 8.0), (19.2, 8.2), (19.6, 3.2)]], circles: &[] };
const LEAVE: Icon = Icon { lines: &[&[(11.0, 4.0), (5.0, 4.0), (5.0, 20.0), (11.0, 20.0)], &[(10.0, 12.0), (20.0, 12.0)], &[(16.0, 8.0), (20.0, 12.0), (16.0, 16.0)]], circles: &[] };
pub const WIFI: Icon = Icon { lines: &[&[(2.8, 9.3), (4.8, 7.7), (7.0, 6.5), (9.5, 5.7), (12.0, 5.5), (14.5, 5.7), (17.0, 6.5), (19.2, 7.7), (21.2, 9.3)], &[(6.5, 13.0), (8.1, 11.7), (10.0, 11.0), (12.0, 10.7), (14.0, 11.0), (15.9, 11.7), (17.5, 13.0)]], circles: &[(12.0, 18.5, 0.8)] };
pub const NO_WIFI: Icon = Icon { lines: &[&[(2.8, 9.3), (4.8, 7.7), (7.0, 6.5), (9.5, 5.7), (12.0, 5.5), (14.5, 5.7), (17.0, 6.5), (19.2, 7.7), (21.2, 9.3)], &[(6.5, 13.0), (8.1, 11.7), (10.0, 11.0), (12.0, 10.7), (14.0, 11.0), (15.9, 11.7), (17.5, 13.0)], &[(4.0, 3.0), (20.0, 21.0)]], circles: &[(12.0, 18.5, 0.8)] };
pub const PROCESSOR: Icon = Icon { lines: &[&[(6.0, 6.0), (18.0, 6.0), (18.0, 18.0), (6.0, 18.0), (6.0, 6.0)], &[(9.0, 2.5), (9.0, 6.0)], &[(9.0, 18.0), (9.0, 21.5)], &[(2.5, 9.0), (6.0, 9.0)], &[(18.0, 9.0), (21.5, 9.0)], &[(15.0, 2.5), (15.0, 6.0)], &[(15.0, 18.0), (15.0, 21.5)], &[(2.5, 15.0), (6.0, 15.0)], &[(18.0, 15.0), (21.5, 15.0)]], circles: &[] };
pub const MEMORY: Icon = Icon { lines: &[&[(3.0, 7.0), (21.0, 7.0), (21.0, 16.0), (3.0, 16.0), (3.0, 7.0)], &[(7.0, 16.0), (7.0, 19.5)], &[(12.0, 16.0), (12.0, 19.5)], &[(17.0, 16.0), (17.0, 19.5)], &[(8.0, 10.0), (8.0, 13.0)], &[(12.0, 10.0), (12.0, 13.0)], &[(16.0, 10.0), (16.0, 13.0)]], circles: &[] };
pub const NETWORK: Icon = Icon { lines: &[&[(8.0, 19.0), (8.0, 5.0)], &[(4.0, 9.0), (8.0, 5.0), (12.0, 9.0)], &[(16.0, 5.0), (16.0, 19.0)], &[(12.0, 15.0), (16.0, 19.0), (20.0, 15.0)]], circles: &[] };
pub const SEARCH: Icon = Icon { lines: &[&[(15.0, 15.0), (20.0, 20.0)]], circles: &[(10.0, 10.0, 6.0)] };
pub const CLOSE: Icon = Icon { lines: &[&[(4.0, 4.0), (20.0, 20.0)], &[(20.0, 4.0), (4.0, 20.0)]], circles: &[] };
pub const MINUS: Icon = Icon { lines: &[&[(4.0, 12.0), (20.0, 12.0)]], circles: &[] };
pub const BOLT: Icon = Icon { lines: &[&[(13.0, 3.0), (6.0, 13.0), (12.0, 13.0), (11.0, 21.0), (18.0, 11.0), (12.0, 11.0), (13.0, 3.0)]], circles: &[] };

pub const HOME: Icon = Icon { lines: &[&[(4.0, 10.5), (12.0, 4.0), (20.0, 10.5), (20.0, 20.0), (14.5, 20.0), (14.5, 14.5), (9.5, 14.5), (9.5, 20.0), (4.0, 20.0), (4.0, 10.5)]], circles: &[] };
pub const DOCUMENT: Icon = Icon { lines: &[&[(6.0, 3.0), (14.0, 3.0), (18.0, 7.0), (18.0, 21.0), (6.0, 21.0), (6.0, 3.0)], &[(9.0, 12.0), (15.0, 12.0)], &[(9.0, 16.0), (15.0, 16.0)]], circles: &[] };
pub const DOWNLOAD: Icon = Icon { lines: &[&[(12.0, 4.0), (12.0, 15.0)], &[(7.0, 10.5), (12.0, 15.5), (17.0, 10.5)], &[(5.0, 20.0), (19.0, 20.0)]], circles: &[] };
pub const PICTURE: Icon = Icon { lines: &[&[(4.0, 5.0), (20.0, 5.0), (20.0, 19.0), (4.0, 19.0), (4.0, 5.0)], &[(4.0, 17.0), (9.0, 12.5), (13.0, 16.0), (16.0, 13.5), (20.0, 17.0)]], circles: &[(9.0, 9.0, 1.0)] };
pub const DISK: Icon = Icon { lines: &[&[(4.0, 7.0), (20.0, 7.0), (21.0, 8.0), (21.0, 16.0), (20.0, 17.0), (4.0, 17.0), (3.0, 16.0), (3.0, 8.0), (4.0, 7.0)], &[(6.5, 12.0), (11.5, 12.0)]], circles: &[(16.5, 12.0, 0.5)] };
pub const TRASH: Icon = Icon { lines: &[&[(4.5, 6.5), (19.5, 6.5)], &[(9.5, 6.5), (9.5, 4.0), (14.5, 4.0), (14.5, 6.5)], &[(6.5, 6.5), (7.5, 20.0), (16.5, 20.0), (17.5, 6.5)], &[(10.0, 10.5), (10.0, 16.5)], &[(14.0, 10.5), (14.0, 16.5)]], circles: &[] };
pub const FOLDER_SIGN: Icon = FOLDER;
pub const TERMINAL_SIGN: Icon = TERMINAL;
pub const RENAME: Icon = PENCIL;
pub const COPY: Icon = Icon { lines: &[&[(9.0, 8.0), (19.0, 8.0), (20.0, 9.0), (20.0, 19.0), (19.0, 20.0), (9.0, 20.0), (8.0, 19.0), (8.0, 9.0), (9.0, 8.0)], &[(16.0, 8.0), (16.0, 5.0), (15.0, 4.0), (5.0, 4.0), (4.0, 5.0), (4.0, 15.0), (5.0, 16.0), (8.0, 16.0)]], circles: &[] };
pub const MOVE: Icon = Icon { lines: &[&[(3.0, 12.0), (15.0, 12.0)], &[(11.0, 7.5), (15.5, 12.0), (11.0, 16.5)], &[(19.0, 5.0), (19.0, 19.0)]], circles: &[] };
pub const OPEN: Icon = Icon { lines: &[&[(14.0, 4.0), (20.0, 4.0), (20.0, 10.0)], &[(20.0, 4.0), (11.5, 12.5)], &[(18.0, 14.0), (18.0, 19.0), (17.0, 20.0), (5.0, 20.0), (4.0, 19.0), (4.0, 7.0), (5.0, 6.0), (10.0, 6.0)]], circles: &[] };
pub const BACK: Icon = Icon { lines: &[&[(14.5, 5.5), (8.0, 12.0), (14.5, 18.5)]], circles: &[] };
pub const ON: Icon = Icon { lines: &[&[(9.5, 5.5), (16.0, 12.0), (9.5, 18.5)]], circles: &[] };
pub const PUT_BACK: Icon = Icon { lines: &[&[(8.0, 4.0), (4.0, 8.0), (8.0, 12.0)], &[(4.0, 8.0), (15.0, 8.0), (18.5, 9.5), (20.0, 13.0), (18.5, 16.5), (15.0, 18.0), (8.0, 18.0)]], circles: &[] };
pub const GRID: Icon = Icon { lines: &[&[(4.0, 4.0), (10.0, 4.0), (10.0, 10.0), (4.0, 10.0), (4.0, 4.0)], &[(14.0, 4.0), (20.0, 4.0), (20.0, 10.0), (14.0, 10.0), (14.0, 4.0)], &[(4.0, 14.0), (10.0, 14.0), (10.0, 20.0), (4.0, 20.0), (4.0, 14.0)], &[(14.0, 14.0), (20.0, 14.0), (20.0, 20.0), (14.0, 20.0), (14.0, 14.0)]], circles: &[] };
pub const LIST: Icon = Icon { lines: &[&[(4.0, 6.5), (20.0, 6.5)], &[(4.0, 12.0), (20.0, 12.0)], &[(4.0, 17.5), (20.0, 17.5)]], circles: &[] };
pub const PLUS: Icon = Icon { lines: &[&[(12.0, 5.0), (12.0, 19.0)], &[(5.0, 12.0), (19.0, 12.0)]], circles: &[] };
pub const EYE: Icon = Icon { lines: &[&[(2.5, 12.0), (6.0, 8.0), (12.0, 6.0), (18.0, 8.0), (21.5, 12.0), (18.0, 16.0), (12.0, 18.0), (6.0, 16.0), (2.5, 12.0)]], circles: &[(12.0, 12.0, 2.5)] };
pub const UP: Icon = Icon { lines: &[&[(5.5, 14.5), (12.0, 8.0), (18.5, 14.5)]], circles: &[] };
pub const DOWN: Icon = Icon { lines: &[&[(5.5, 9.5), (12.0, 16.0), (18.5, 9.5)]], circles: &[] };
pub const INFO: Icon = Icon { lines: &[&[(12.0, 11.0), (12.0, 16.0)]], circles: &[(12.0, 12.0, 8.5), (12.0, 7.8, 0.4)] };
pub const PIN: Icon = Icon { lines: &[&[(9.0, 4.0), (15.0, 4.0)], &[(10.0, 4.0), (10.0, 9.5), (7.0, 14.0), (17.0, 14.0), (14.0, 9.5), (14.0, 4.0)], &[(12.0, 14.0), (12.0, 20.0)]], circles: &[] };
pub const UNDO: Icon = PUT_BACK;
pub const REDO: Icon = Icon { lines: &[&[(16.0, 4.0), (20.0, 8.0), (16.0, 12.0)], &[(20.0, 8.0), (9.0, 8.0), (5.5, 9.5), (4.0, 13.0), (5.5, 16.5), (9.0, 18.0), (16.0, 18.0)]], circles: &[] };
pub const DONE: Icon = Icon { lines: &[&[(5.0, 12.5), (9.5, 17.0), (19.0, 7.5)]], circles: &[] };
/// A globe with the lines that go from pole to pole.
const MERIDIAN: Icon = Icon {
    lines: &[
        &[(12.0, 3.0), (10.4, 5.0), (9.2, 7.2), (8.5, 9.6), (8.25, 12.0), (8.5, 14.4), (9.2, 16.8), (10.4, 19.0), (12.0, 21.0)],
        &[(12.0, 3.0), (13.6, 5.0), (14.8, 7.2), (15.5, 9.6), (15.75, 12.0), (15.5, 14.4), (14.8, 16.8), (13.6, 19.0), (12.0, 21.0)],
    ],
    circles: &[(12.0, 12.0, 9.0)],
};
/// Day and night: a circle that's half full.
const EQUINOX: Icon = Icon {
    lines: &[&[(12.0, 3.5), (12.0, 20.5)], &[(10.5, 4.5), (10.5, 19.5)], &[(9.0, 5.0), (9.0, 19.0)], &[(7.5, 6.0), (7.5, 18.0)], &[(6.0, 7.5), (6.0, 16.5)], &[(4.8, 9.5), (4.8, 14.5)]],
    circles: &[(12.0, 12.0, 8.5)],
};

/// Those that a program's `.desktop` file can name with `Icon=`, and which of
/// `SIGNS` is behind them.
const NAMED: [(&str, Icon, usize); 12] = [
    ("folder", FOLDER, 0),
    ("equinox", EQUINOX, 0),
    ("meridian", MERIDIAN, 2),
    ("terminal", TERMINAL, 1),
    ("settings", SETTINGS, 2),
    ("drawing", PENCIL, 3),
    ("nvim", NEOVIM, 4),
    ("activity", PULSE, 5),
    ("computer", COMPUTER, 6),
    ("power", POWER, 2),
    ("restart", RESTART, 2),
    ("leave", LEAVE, 2),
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

/// The one of that name, by itself.
pub fn named(name: &str) -> Option<&'static Icon> {
    static ALL: [(&str, Icon, usize); NAMED.len()] = NAMED;
    ALL.iter().find(|(known, ..)| *known == name).map(|(_, icon, _)| icon)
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
