//! The parts that windows are put together from, so that they look and behave
//! alike everywhere: see design.md. A program says where they are and how they
//! stand, and what a press of them does.

use crate::font::{self, BODY, TITLE};
use crate::picture::{Area, Picture, mix};
use crate::server::look::draw_panel;
use crate::style::{Palette, ROUND_BUTTON};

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
