//! settings: how the desktop looks, and its clock. What's chosen counts at
//! once.

use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use velocity::client::{self, Event, Window};
use velocity::clock;
use velocity::devices::{ESCAPE, LEFT_BUTTON};
use velocity::picture::{Area, LETTER_HEIGHT, LETTER_WIDTH, Picture};
use velocity::server::look;
use velocity::settings::{ACCENTS, BACKGROUNDS, FARTHEST_EAST, FARTHEST_WEST, Settings};

const WIDTH: i32 = 480;
const HEIGHT: i32 = 440;
const PAPER: u32 = 0x1C1C1F;
const LIGHT: u32 = 0xFFFFFF;
const WORDS: u32 = 0xE6E6EA;
const FAINT: u32 = 0x9A9AA6;
const LEFT: i32 = 24;

/// What can be clicked.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Choice {
    Background(usize),
    Accent(usize),
    TwelveHours(bool),
    /// So many minutes more.
    Zone(i32),
}

fn choices() -> Vec<(Choice, Area)> {
    let backgrounds = (0..BACKGROUNDS.len()).map(|index| {
        let (column, row) = (index as i32 % 3, index as i32 / 3);
        (Choice::Background(index), Area::new(LEFT + column * 146, 50 + row * 92, 140, 84))
    });
    let accents = (0..ACCENTS.len()).map(|index| (Choice::Accent(index), Area::new(LEFT + index as i32 * 44, 272, 36, 36)));
    let clock = [(Choice::TwelveHours(false), Area::new(LEFT, 356, 60, 28)), (Choice::TwelveHours(true), Area::new(LEFT + 64, 356, 60, 28))];
    let zone = [(Choice::Zone(-30), Area::new(218, 356, 32, 28)), (Choice::Zone(30), Area::new(342, 356, 32, 28))];
    backgrounds.chain(accents).chain(clock).chain(zone).collect()
}

fn middle(picture: &mut Picture, area: Area, words: &str, colour: u32) {
    let left = area.left + (area.width() - words.chars().count() as i32 * LETTER_WIDTH) / 2;
    picture.text(left, area.top + (area.height() - LETTER_HEIGHT) / 2, words, colour);
}

fn draw(picture: &mut Picture, settings: &Settings, small: &[Picture], on: Option<Choice>, trouble: &str) {
    let whole = picture.whole();
    picture.fill(whole, PAPER);
    let accent = settings.accent_colour();
    for (top, words) in [(22, "Background"), (244, "Colour"), (328, "Clock")] {
        picture.text(LEFT, top, words, FAINT);
    }
    picture.text(218, 328, "Time zone", FAINT);
    for (choice, area) in choices() {
        let chosen = match choice {
            Choice::Background(index) => index == settings.background,
            Choice::Accent(index) => index == settings.accent,
            Choice::TwelveHours(twelve) => twelve == settings.twelve_hours,
            Choice::Zone(_) => false,
        };
        let touched = on == Some(choice);
        let mut panel = |area: Area, round: i32, colour: u32, much: u32| look::draw_panel(picture, area, round, colour, much, whole);
        match choice {
            Choice::Background(index) => {
                if chosen || touched {
                    panel(area, 9, if chosen { accent } else { LIGHT }, if chosen { 255 } else { 50 });
                }
                let inside = area.grown(-3);
                for y in 0..small[index].height {
                    let line = &mut picture.line_mut(inside.top as usize + y)[inside.left as usize..][..small[index].width];
                    line.copy_from_slice(small[index].line(y));
                }
                let name = BACKGROUNDS[index];
                let name = name[..1].to_uppercase() + &name[1..];
                picture.text(inside.left + 8, inside.bottom - 20, &name, WORDS);
            }
            Choice::Accent(index) => {
                if chosen || touched {
                    panel(area, 18, LIGHT, if chosen { 230 } else { 60 });
                    panel(area.grown(-2), 16, PAPER, 255);
                }
                panel(area.grown(-5), 13, ACCENTS[index].1, 255);
            }
            Choice::TwelveHours(_) | Choice::Zone(_) => {
                let (colour, much) = if chosen { (accent, 130) } else { (LIGHT, if touched { 44 } else { 22 }) };
                panel(area, 7, colour, much);
                let words = match choice {
                    Choice::TwelveHours(true) => "12 h",
                    Choice::TwelveHours(false) => "24 h",
                    Choice::Zone(minutes) if minutes < 0 => "-",
                    _ => "+",
                };
                middle(picture, area, words, WORDS);
            }
        }
    }
    middle(picture, Area::new(250, 356, 92, 28), &clock::zone(settings.zone), WORDS);
    let (words, colour) = if trouble.is_empty() { (format!("It's {}", now(settings)), WORDS) } else { (trouble.to_string(), 0xFF5F57) };
    picture.text(LEFT, 402, &words, colour);
}

fn now(settings: &Settings) -> String {
    let seconds = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs());
    clock::text(seconds as i64, settings.zone, settings.twelve_hours)
}

fn run() -> std::io::Result<()> {
    let mut window = Window::open("Settings", WIDTH as usize, HEIGHT as usize)?;
    // (There's nothing more to see in a larger one.)
    window.set_least(WIDTH, HEIGHT);
    window.set_most(WIDTH, HEIGHT);
    let small: Vec<Picture> = (0..BACKGROUNDS.len()).map(|index| look::background(134, 78, index)).collect();
    let mut settings = Settings::load();
    let (mut at, mut trouble, mut before) = (None, String::new(), None);
    loop {
        let on = at.and_then(|(x, y)| choices().into_iter().find(|(_, area)| area.has(x, y))).map(|(choice, _)| choice);
        let seen = Some((settings, on, trouble.clone(), now(&settings), window.picture.width, window.picture.height));
        if seen != before {
            // It may be smaller for a moment, whatever was asked for.
            let mut picture = Picture::new(WIDTH as usize, HEIGHT as usize);
            draw(&mut picture, &settings, &small, on, &trouble);
            let whole = window.picture.whole();
            window.picture.fill(whole, PAPER);
            let width = picture.width.min(window.picture.width);
            for y in 0..picture.height.min(window.picture.height) {
                window.picture.line_mut(y)[..width].copy_from_slice(&picture.line(y)[..width]);
            }
            window.show(whole);
            before = seen;
        }
        match window.event(Some(Duration::from_secs(1)))? {
            Some(Event::Pointer(x, y)) => at = Some((x, y)),
            Some(Event::Away) => at = None,
            Some(Event::Button(code, true)) if code == LEFT_BUTTON as u32 => {
                match on {
                    None => continue,
                    Some(Choice::Background(index)) => settings.background = index,
                    Some(Choice::Accent(index)) => settings.accent = index,
                    Some(Choice::TwelveHours(twelve)) => settings.twelve_hours = twelve,
                    Some(Choice::Zone(minutes)) => settings.zone = (settings.zone + minutes).clamp(FARTHEST_WEST, FARTHEST_EAST),
                }
                trouble = settings.save().err().map_or(String::new(), |error| format!("It can't be kept: {error}"));
            }
            Some(Event::Close) => return Ok(()),
            Some(Event::Key(code, true)) if code == ESCAPE as u32 => return Ok(()),
            _ => {}
        }
    }
}

fn main() -> ExitCode {
    client::end("settings", run())
}
