//! The colours and sizes of everything that's drawn, as design.md has them.
//! Nothing else picks a colour of its own.

use crate::picture::mix;
#[cfg(test)]
use crate::settings::LEAST_SOLID;
use crate::settings::{ACCENTS, Settings};

/// The colours, by what they're for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Palette {
    /// Windows, panels and the bar; cards on them; and what's a bit lower:
    /// fields for text, and the bars of windows.
    pub ground: u32,
    pub raised: u32,
    pub sunk: u32,
    pub words: u32,
    pub faint: u32,
    /// Edges: a colour, and how much of it, from 0 to 255.
    pub line: (u32, u32),
    /// What's chosen or in front, and what's written on that.
    pub accent: u32,
    pub on_accent: u32,
    /// The chosen one of a list.
    pub soft: u32,
    /// What can't be undone.
    pub danger: u32,
}

impl Palette {
    pub fn of(settings: &Settings) -> Palette {
        let (_, light, dark) = ACCENTS[settings.accent];
        if settings.dark {
            Palette {
                ground: 0x212329,
                raised: 0x2C2F37,
                sunk: 0x17191E,
                words: 0xECEDF1,
                faint: 0xA3A8B4,
                line: (0xFFFFFF, 31),
                accent: dark,
                on_accent: mix(0, dark, 40),
                soft: mix(0x212329, dark, 54),
                danger: 0xFF8A80,
            }
        } else {
            Palette {
                ground: 0xF4F5F8,
                raised: 0xFFFFFF,
                sunk: 0xE6E8EE,
                words: 0x1B1D23,
                faint: 0x5A5F6B,
                line: (0x1B1D23, 36),
                accent: light,
                on_accent: 0xFFFFFF,
                soft: mix(0xF4F5F8, light, 36),
                danger: 0xB3372F,
            }
        }
    }
}

/// What floats over its window takes the window's colours: a little of the
/// accent is in it, and what's behind shines through, blurred. The higher it
/// floats, the less. How much of its own colour there is, from 0 to 255:
const NEAR: u32 = 222;
/// (In the dark, bright things shine through more.)
const NEAR_DARK: u32 = 240;
pub const FAR: u32 = 248;

impl Palette {
    pub fn floating(&self) -> u32 {
        mix(self.raised, self.accent, 10)
    }

    pub fn near(&self) -> u32 {
        // (Its words are lighter than what they're on.)
        if self.words > self.ground { NEAR_DARK } else { NEAR }
    }
}

impl Palette {
    /// For the desktop's own panels, of which one chooses how much shows
    /// through: with more of that, the words on them stand out more.
    pub fn on_glass(self, much: u32) -> Palette {
        if much >= self.near() {
            return self;
        }
        let words = if self.words > self.ground { 0xFFFFFF } else { self.words };
        Palette { words, faint: words, ..self }
    }
}

/// How round corners are.
pub const ROUND_SMALL: i32 = 6;
pub const ROUND_BUTTON: i32 = 8;
pub const ROUND_WINDOW: i32 = 12;
pub const ROUND_PANEL: i32 = 14;

/// The colours behind programs' signs, with white on them.
pub const SIGNS: [u32; 7] = [0x2F7FA8, 0x2E8276, 0x66708A, 0xB4567A, 0x4F8447, 0xA8672B, 0x7259B0];

/// The terminal is dark in both.
pub const TERMINAL: u32 = 0x17191E;
pub const TERMINAL_WORDS: u32 = 0xECEDF1;
/// Behind what's chosen there.
pub const TERMINAL_CHOSEN: u32 = 0x2B5F6E;

#[test]
fn all_can_be_read() {
    let light = |colour: u32| {
        let part = |shift: u32| {
            let part = (colour >> shift & 0xFF) as f32 / 255.0;
            if part <= 0.04045 { part / 12.92 } else { ((part + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * part(16) + 0.7152 * part(8) + 0.0722 * part(0)
    };
    let contrast = |one: u32, other: u32| {
        let (one, other) = (light(one), light(other));
        (one.max(other) + 0.05) / (one.min(other) + 0.05)
    };
    assert!(contrast(TERMINAL_WORDS, TERMINAL_CHOSEN) >= 4.5);
    for dark in [false, true] {
        for accent in 0..ACCENTS.len() {
            let palette = Palette::of(&Settings { dark, accent, ..Settings::default() });
            let Palette { ground, raised, sunk, words, faint, soft, danger, .. } = palette;
            let mut pairs = vec![(palette.on_accent, palette.accent), (danger, ground), (ground, danger), (palette.accent, ground)];
            pairs.extend([ground, raised, sunk, soft].map(|under| (words, under)));
            pairs.extend([ground, raised, sunk].map(|under| (faint, under)));
            // Whatever shines through, though never as sharp as a letter.
            for much in [palette.near(), FAR] {
                for behind in [ground, sunk, raised, soft, palette.accent, mix(ground, words, 90)] {
                    let under = mix(behind, palette.floating(), much);
                    pairs.extend([(words, under), (faint, under), (danger, under)]);
                }
            }
            // The desktop's own can be over anything, even all white.
            for solid in LEAST_SOLID..=100 {
                let much = solid as u32 * 255 / 100;
                let on_glass = palette.on_glass(much);
                for behind in [0, 0xFFFFFF, ground, palette.accent] {
                    let under = mix(behind, palette.floating(), much);
                    if much < palette.near() || solid == 100 {
                        pairs.extend([(on_glass.words, under), (on_glass.faint, under)]);
                    }
                }
            }
            for (above, under) in pairs {
                let contrast = contrast(above, under);
                assert!(contrast >= 4.5, "{above:06X} on {under:06X}: {contrast:.1} (dark {dark}, accent {accent})");
            }
        }
    }
}
