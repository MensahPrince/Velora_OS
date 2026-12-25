//! drawpad: a window to draw in, to try the desktop with. The left button
//! draws, the right one wipes it, the wheel changes the brush, and Esc closes
//! it.

use std::process::ExitCode;

use velocity::client::{self, Event, Window};
use velocity::devices::{ESCAPE, LEFT_BUTTON, RIGHT_BUTTON};
use velocity::font::{self, NOTE};
use velocity::picture::{Area, Picture};
use velocity::settings::Settings;
use velocity::style::Palette;

const COLOURS: [u32; 6] = [0xFF5F57, 0xFEBC2E, 0x28C840, 0x4DA3FF, 0xC58CFF, 0x8A8F9C];
/// The line at the bottom that says what comes.
const LINE: i32 = 24;

#[derive(Default)]
struct Pad {
    at: Option<(i32, i32)>,
    drawing: bool,
    brush: i32,
    key: Option<(u32, bool)>,
    in_front: bool,
    moves: u32,
}

impl Pad {
    fn line_to(&mut self, picture: &mut Picture, x: i32, y: i32) -> Area {
        let (from_x, from_y) = self.at.unwrap_or((x, y));
        let steps = (x - from_x).abs().max((y - from_y).abs()).max(1);
        let mut changed = Area::NONE;
        for step in 0..=steps {
            let between = |from: i32, to: i32| from + (to - from) * step / steps;
            let colour = COLOURS[self.brush as usize % COLOURS.len()];
            changed = changed.with(picture.disc(between(from_x, x), between(from_y, y), 2 + self.brush, colour));
        }
        changed
    }

    fn say(&self, picture: &mut Picture, palette: &Palette) -> Area {
        let line = Area { top: picture.height as i32 - LINE, ..picture.whole() };
        picture.fill(line, palette.sunk);
        let place = self.at.map_or("away".to_string(), |(x, y)| format!("{x},{y}"));
        let key = self.key.map_or("none".to_string(), |(code, down)| format!("{code} {}", if down { "down" } else { "up" }));
        let words = format!("{}x{}  at {place}  moves {}  brush {}  key {key}{}", picture.width, picture.height, self.moves, self.brush, if self.in_front { "" } else { "  behind" });
        font::write(picture, 12, line.top + (LINE - NOTE.line) / 2, &words, NOTE, palette.faint, line);
        line
    }
}

fn run(title: &str) -> std::io::Result<()> {
    let mut window = Window::open(title, 520, 340)?;
    window.set_least(200, 100);
    let palette = Palette::of(&Settings::load());
    let mut pad = Pad { brush: 2, ..Pad::default() };
    window.picture.fill(window.picture.whole(), palette.ground);
    loop {
        let words = pad.say(&mut window.picture, &palette);
        window.show(words);
        let old = window.picture.clone();
        let Some(event) = window.event(None)? else { continue };
        let mut changed = Area::NONE;
        match event {
            Event::Size => {
                // What there was stays, as far as it fits.
                window.picture.fill(window.picture.whole(), palette.ground);
                let width = old.width.min(window.picture.width);
                for y in 0..(old.height - LINE as usize).min(window.picture.height) {
                    window.picture.line_mut(y)[..width].copy_from_slice(&old.line(y)[..width]);
                }
                changed = window.picture.whole();
            }
            Event::Pointer(x, y) => {
                pad.moves += 1;
                if pad.drawing {
                    changed = pad.line_to(&mut window.picture, x, y);
                }
                pad.at = Some((x, y));
            }
            Event::Away => (pad.at, pad.drawing) = (None, false),
            Event::Button(code, down) if code == LEFT_BUTTON as u32 => {
                pad.drawing = down;
                if let (true, Some((x, y))) = (down, pad.at) {
                    changed = pad.line_to(&mut window.picture, x, y);
                }
            }
            Event::Button(code, true) if code == RIGHT_BUTTON as u32 => {
                window.picture.fill(window.picture.whole(), palette.ground);
                changed = window.picture.whole();
            }
            Event::Button(..) => {}
            Event::Wheel(steps) => pad.brush = (pad.brush + steps).clamp(0, 30),
            Event::Key(code, true) if code == ESCAPE as u32 => return Ok(()),
            Event::Key(code, down) => pad.key = Some((code, down)),
            Event::Front(front) => pad.in_front = front,
            Event::Close => return Ok(()),
            Event::Held(_) | Event::File | Event::Free | Event::Pasted => {}
        }
        window.show(changed);
    }
}

fn main() -> ExitCode {
    let title = std::env::args().nth(1).unwrap_or("Drawing".to_string());
    client::end("drawpad", run(&title))
}
