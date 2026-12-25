//! The parts that windows are put together from, so that they look and behave
//! alike everywhere: see design.md. A program says where they are and how they
//! stand, and what a press of them does.

use crate::font::{self, BODY, TITLE};
use crate::icon::{self, Icon};
use crate::picture::{Area, Picture, mix};
use crate::server::look::{draw_panel, draw_picture, draw_shadow};
use crate::style::{FAR, Palette, ROUND_BUTTON, ROUND_PANEL};

/// How a part stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct State {
    /// It's the one of several that counts.
    pub chosen: bool,
    /// The pointer is on it, and it's pressed.
    pub on: bool,
    pub pressed: bool,
    /// The keyboard has come to it: Enter presses it.
    pub reached: bool,
}

/// A line around `area`, with a gap. It's drawn before what's inside, on
/// `ground`.
pub fn ring(to: &mut Picture, area: Area, round: i32, colour: u32, palette: &Palette, clip: Area) {
    draw_panel(to, area.grown(4), round + 4, colour, 255, clip);
    draw_panel(to, area.grown(2), round + 2, palette.ground, 255, clip);
}

pub fn button(to: &mut Picture, area: Area, words: &str, state: State, palette: &Palette, clip: Area) {
    if state.reached {
        ring(to, area, ROUND_BUTTON, palette.words, palette, clip);
    }
    let (under, colour) = if state.chosen { (palette.accent, palette.on_accent) } else { (palette.sunk, palette.words) };
    let much = if state.pressed { 60 } else if state.on { 24 } else { 0 };
    draw_panel(to, area, ROUND_BUTTON, mix(under, colour, much), 255, clip);
    font::write_in(to, area, words, if state.chosen { TITLE } else { BODY }, colour, clip);
}

/// How high something floats over its window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Height {
    /// A menu, a bar or a note: just above it.
    Near,
    /// A question, which has to be answered first: far above, so the window
    /// is darker.
    Far,
}

/// What a menu, a note or a question is on. It has the colours of its window,
/// which shines through: see `style::FAR`.
pub fn float(to: &mut Picture, area: Area, height: Height, palette: &Palette) {
    let whole = to.whole();
    if height == Height::Far {
        draw_panel(to, whole, 0, 0x0A0C18, 80, whole);
    }
    let much = if height == Height::Far { FAR } else { palette.near() };
    glass(to, area.within(whole), much, if height == Height::Far { 90.0 } else { 45.0 }, palette, whole);
}

/// A panel with a shadow, through which one sees what's behind, blurred.
/// `much` of 255 is its own colour. `clip` has to have all of it, or nothing:
/// a part would be blurred with what isn't drawn yet.
pub fn glass(to: &mut Picture, area: Area, much: u32, shadow: f32, palette: &Palette, clip: Area) {
    let there = area.within(to.whole());
    let behind = (!there.within(clip).is_empty()).then(|| {
        let mut behind = to.part(there);
        let all = behind.whole();
        if much < 255 {
            behind.soften(all, 12);
        }
        draw_panel(&mut behind, all, 0, palette.floating(), much, all);
        behind
    });
    draw_shadow(to, area, shadow, clip);
    let (line, strength) = palette.line;
    draw_panel(to, area.grown(1), ROUND_PANEL + 1, line, strength, clip);
    if let Some(behind) = behind {
        draw_picture(to, area, ROUND_PANEL, &behind, clip);
    }
}

/// Something of which there can be more or less: `part` of a hundred.
pub fn slider(to: &mut Picture, area: Area, part: u32, state: State, palette: &Palette, clip: Area) {
    let middle = (area.top + area.bottom) / 2;
    let line = Area { top: middle - 2, bottom: middle + 2, ..area };
    let at = area.left + SLIDER / 2 + (area.width() - SLIDER) * part.min(100) as i32 / 100;
    draw_panel(to, line, 2, mix(palette.sunk, palette.words, 40), 255, clip);
    draw_panel(to, Area { right: at, ..line }, 2, palette.accent, 255, clip);
    let knob = Area::new(at - SLIDER / 2, middle - SLIDER / 2, SLIDER, SLIDER);
    if state.reached {
        ring(to, knob, SLIDER / 2, palette.words, palette, clip);
    }
    let much = if state.pressed { 60 } else if state.on { 24 } else { 0 };
    draw_panel(to, knob, SLIDER / 2, mix(palette.accent, palette.on_accent, much), 255, clip);
}

/// How large what one pulls is.
const SLIDER: i32 = 16;

/// Which part of a hundred is at `x`.
pub fn slider_at(area: Area, x: i32) -> u32 {
    let room = (area.width() - SLIDER).max(1);
    ((x - area.left - SLIDER / 2).clamp(0, room) * 100 / room) as u32
}

/// How much room `action` needs.
pub fn action_width(words: &str, with_icon: bool) -> i32 {
    font::width(words, BODY) + 24 + if with_icon { 24 } else { 0 }
}

/// Something to press that's plain until the pointer or the keyboard is on it:
/// in bars and menus.
pub fn action(to: &mut Picture, area: Area, icon: Option<&Icon>, words: &str, colour: u32, state: State, palette: &Palette, clip: Area) {
    if state.on || state.reached || state.chosen {
        draw_panel(to, area, ROUND_BUTTON, mix(palette.soft, palette.accent, if state.pressed { 60 } else { 0 }), 255, clip);
    }
    let mut left = area.left + 12;
    if let Some(icon) = icon {
        icon::draw(to, Area::new(left, area.top + (area.height() - 16) / 2, 16, 16), icon, colour, clip);
        left += 24;
    }
    font::write(to, left, area.top + (area.height() - BODY.line) / 2, words, BODY, colour, clip.within(area));
}

/// A button that's only an icon.
pub fn icon_button(to: &mut Picture, area: Area, icon: &Icon, state: State, usable: bool, palette: &Palette, clip: Area) {
    if state.chosen || state.on && usable {
        let under = if state.chosen { palette.soft } else { palette.sunk };
        draw_panel(to, area, ROUND_BUTTON, mix(under, palette.words, if state.pressed { 40 } else { 0 }), 255, clip);
    }
    let colour = if usable { palette.words } else { mix(palette.ground, palette.words, 90) };
    icon::draw(to, Area::new(area.left + (area.width() - 18) / 2, area.top + (area.height() - 18) / 2, 18, 18), icon, colour, clip);
}

/// How far down something is that's longer than its room: `area` is where the
/// bar can be, and the answer where it is.
pub fn scrollbar(area: Area, shift: i32, length: i32, room: i32) -> Option<Area> {
    if length <= room || area.height() <= 0 {
        return None;
    }
    let size = (area.height() as i64 * room as i64 / length as i64).max(24).min(area.height() as i64) as i32;
    let top = area.top + ((area.height() - size) as i64 * shift as i64 / (length - room) as i64) as i32;
    Some(Area { top, bottom: top + size, ..area })
}
