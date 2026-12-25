//! settings: how the desktop looks, and its clock. What's chosen counts at
//! once. By mouse, or with Tab, the arrows and Enter.

use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use velocity::client::{self, Event, Window};
use velocity::clock;
use velocity::devices::{ESCAPE, LEFT_BUTTON};
use velocity::font::{self, BODY, NOTE, TITLE};
use velocity::parts::{self, State};
use velocity::picture::{Area, Picture, mix};
use velocity::server::look;
use velocity::settings::{ACCENTS, BACKGROUNDS, DOCKS, FARTHEST_EAST, FARTHEST_WEST, LEAST_SOLID, Settings};
use velocity::style::{Palette, ROUND_BUTTON};

const WIDTH: i32 = 480;
const HEIGHT: i32 = 548;
const LEFT: i32 = 24;
const SECOND: i32 = 240;
const SKY: (i32, i32) = (136, 72);
const DOT: i32 = 28;

const TAB: u32 = 15;
const ENTER: [u32; 3] = [28, 96, 57];
const BACK: [u32; 2] = [103, LESS];
const LESS: u32 = 105;
const MORE: u32 = 106;
const ON: [u32; 3] = [TAB, MORE, 108];

/// What can be clicked.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Choice {
    Dark(bool),
    Background(usize),
    Accent(usize),
    TwelveHours(bool),
    /// So much hides what's behind the islands and the dock.
    Solid(u8),
    Dock(usize),
    /// So many minutes more.
    Zone(i32),
}

const HEADINGS: [(i32, i32, &str); 7] = [(LEFT, 20, "Look"), (LEFT, 92, "Background"), (LEFT, 296, "Colour"), (LEFT, 368, "Panel opacity"), (SECOND, 368, "Dock size"), (LEFT, 440, "Clock"), (SECOND, 440, "Time zone")];

/// How solid the islands and the dock are is pulled here.
const SOLID: Area = Area { left: LEFT, top: 396, right: LEFT + 140, bottom: 424 };
const STEP: u8 = 5;

fn choices() -> Vec<(Choice, Area)> {
    let look = [(Choice::Dark(false), Area::new(LEFT, 48, 72, 28)), (Choice::Dark(true), Area::new(LEFT + 80, 48, 72, 28))];
    let backgrounds = (0..BACKGROUNDS.len()).map(|index| {
        let (column, row) = (index as i32 % 3, index as i32 / 3);
        (Choice::Background(index), Area::new(LEFT + column * (SKY.0 + 12), 120 + row * (SKY.1 + 12), SKY.0, SKY.1))
    });
    let accents = (0..ACCENTS.len()).map(|index| (Choice::Accent(index), Area::new(LEFT + index as i32 * (DOT + 16), 324, DOT, DOT)));
    // (The first is all of the slider. Which it is depends on where.)
    let solid = std::iter::once((Choice::Solid(0), SOLID));
    let docks = (0..DOCKS.len()).map(|index| (Choice::Dock(index), Area::new(SECOND + index as i32 * 72, 396, 64, 28)));
    let clock = [(Choice::TwelveHours(false), Area::new(LEFT, 468, 72, 28)), (Choice::TwelveHours(true), Area::new(LEFT + 80, 468, 72, 28))];
    let zone = [(Choice::Zone(-30), Area::new(SECOND, 468, 32, 28)), (Choice::Zone(30), Area::new(SECOND + 132, 468, 32, 28))];
    look.into_iter().chain(backgrounds).chain(accents).chain(solid).chain(docks).chain(clock).chain(zone).collect()
}

/// Which of the choices the pointer is on, is pressed, and the keyboard has
/// come to.
#[derive(Clone, Copy, PartialEq, Default)]
struct Hands {
    on: Option<Choice>,
    pressed: bool,
    reached: Option<usize>,
}

fn draw(picture: &mut Picture, settings: &Settings, small: &[Picture], hands: Hands, trouble: &str) {
    let palette = Palette::of(settings);
    let whole = picture.whole();
    picture.fill(whole, palette.ground);
    for (left, top, words) in HEADINGS {
        font::write(picture, left, top, words, TITLE, palette.words, whole);
    }
    for (index, (choice, area)) in choices().into_iter().enumerate() {
        let chosen = match choice {
            Choice::Dark(dark) => dark == settings.dark,
            Choice::Background(index) => index == settings.background,
            Choice::Accent(index) => index == settings.accent,
            Choice::TwelveHours(twelve) => twelve == settings.twelve_hours,
            Choice::Dock(index) => index == settings.dock,
            Choice::Solid(_) | Choice::Zone(_) => false,
        };
        let on = hands.on == Some(choice);
        let state = State { chosen, on, pressed: on && hands.pressed, reached: hands.reached == Some(index) };
        // Around what has no room for a sign of its own.
        let around = if state.reached { Some(palette.words) } else if chosen { Some(palette.accent) } else if on { Some(mix(palette.ground, palette.words, 60)) } else { None };
        match choice {
            Choice::Background(index) => {
                if let Some(colour) = around {
                    parts::ring(picture, area, ROUND_BUTTON, colour, &palette, whole);
                }
                look::draw_picture(picture, area, ROUND_BUTTON, &small[index], whole);
                let name = BACKGROUNDS[index];
                let name = name[..1].to_uppercase() + &name[1..];
                // (On the background's own colours, with a shade under it.)
                font::write(picture, area.left + 9, area.top + 9, &name, NOTE, 0x000000, area);
                font::write(picture, area.left + 8, area.top + 8, &name, NOTE, 0xFFFFFF, area);
            }
            Choice::Accent(index) => {
                if let Some(colour) = around {
                    parts::ring(picture, area, DOT / 2, colour, &palette, whole);
                }
                let (_, light, dark) = ACCENTS[index];
                look::draw_panel(picture, area, DOT / 2, if settings.dark { dark } else { light }, 255, whole);
            }
            Choice::Solid(_) => {
                let range = 100 - LEAST_SOLID as u32;
                parts::slider(picture, area, (settings.solid - LEAST_SOLID) as u32 * 100 / range, state, &palette, whole);
                font::write(picture, area.right + 12, area.top + 4, &format!("{}%", settings.solid), BODY, palette.words, whole);
            }
            _ => {
                let words = match choice {
                    Choice::Dock(index) => ["Small", "Medium", "Large"][index],
                    Choice::Dark(true) => "Dark",
                    Choice::Dark(false) => "Light",
                    Choice::TwelveHours(true) => "12 h",
                    Choice::TwelveHours(false) => "24 h",
                    Choice::Zone(minutes) if minutes < 0 => "−",
                    _ => "+",
                };
                parts::button(picture, area, words, state, &palette, whole);
            }
        }
    }
    font::write_in(picture, Area::new(SECOND + 32, 468, 100, 28), &clock::zone(settings.zone), BODY, palette.words, whole);
    let (words, colour) = if trouble.is_empty() { (format!("It's {}", now(settings)), palette.faint) } else { (trouble.to_string(), palette.danger) };
    font::write(picture, LEFT, 512, &words, NOTE, colour, whole);
}

fn now(settings: &Settings) -> String {
    let seconds = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs());
    clock::text(seconds as i64, settings.zone, settings.twelve_hours)
}

/// What the slider says at `x`, in whole steps.
fn solid_at(x: i32) -> Choice {
    let steps = ((100 - LEAST_SOLID) / STEP) as u32;
    Choice::Solid(LEAST_SOLID + ((parts::slider_at(SOLID, x) * steps + 50) / 100) as u8 * STEP)
}

fn choose(settings: &mut Settings, choice: Choice) {
    match choice {
        Choice::Dark(dark) => settings.dark = dark,
        Choice::Background(index) => settings.background = index,
        Choice::Accent(index) => settings.accent = index,
        Choice::Solid(solid) => settings.solid = solid.clamp(LEAST_SOLID, 100),
        Choice::Dock(index) => settings.dock = index,
        Choice::TwelveHours(twelve) => settings.twelve_hours = twelve,
        Choice::Zone(minutes) => settings.zone = (settings.zone + minutes).clamp(FARTHEST_WEST, FARTHEST_EAST),
    }
}

fn run() -> std::io::Result<()> {
    let mut window = Window::open("Settings", WIDTH as usize, HEIGHT as usize)?;
    // (There's nothing more to see in a larger one.)
    window.set_least(WIDTH, HEIGHT);
    window.set_most(WIDTH, HEIGHT);
    let small: Vec<Picture> = (0..BACKGROUNDS.len()).map(|index| look::background(SKY.0 as usize, SKY.1 as usize, index)).collect();
    let mut settings = Settings::load();
    let (mut at, mut trouble, mut before) = (None, String::new(), None);
    let mut hands = Hands::default();
    // The slider is being pulled: also when the pointer has left it.
    let mut pulled = false;
    let count = choices().len();
    loop {
        let under = at.and_then(|(x, y)| choices().into_iter().find(|(_, area)| area.has(x, y))).map(|(choice, _)| choice);
        hands.on = if pulled { Some(Choice::Solid(0)) } else { under };
        let seen = Some((settings, hands, trouble.clone(), now(&settings), window.picture.width, window.picture.height));
        if seen != before {
            // It may be smaller for a moment, whatever was asked for.
            let mut picture = Picture::new(WIDTH as usize, HEIGHT as usize);
            draw(&mut picture, &settings, &small, hands, &trouble);
            let whole = window.picture.whole();
            window.picture.fill(whole, Palette::of(&settings).ground);
            let width = picture.width.min(window.picture.width);
            for y in 0..picture.height.min(window.picture.height) {
                window.picture.line_mut(y)[..width].copy_from_slice(&picture.line(y)[..width]);
            }
            window.show(whole);
            before = seen;
        }
        let chosen = match window.event(Some(Duration::from_secs(1)))? {
            Some(Event::Pointer(x, y)) => {
                at = Some((x, y));
                pulled.then(|| solid_at(x))
            }
            Some(Event::Away) => {
                (at, hands.pressed, pulled) = (None, false, false);
                None
            }
            Some(Event::Button(code, down)) if code == LEFT_BUTTON as u32 => {
                (hands.pressed, hands.reached) = (down, None);
                pulled = down && matches!(hands.on, Some(Choice::Solid(_)));
                match (at, hands.on.filter(|_| down)) {
                    (Some((x, _)), Some(Choice::Solid(_))) => Some(solid_at(x)),
                    (_, choice) => choice,
                }
            }
            Some(Event::Close) => return Ok(()),
            Some(Event::Key(code, true)) => match code {
                code if code == ESCAPE as u32 => return Ok(()),
                LESS | MORE if hands.reached.is_some_and(|index| matches!(choices()[index].0, Choice::Solid(_))) => {
                    let less = settings.solid.saturating_sub(STEP);
                    Some(Choice::Solid(if code == LESS { less } else { settings.solid + STEP }))
                }
                code if ON.contains(&code) => {
                    hands.reached = Some(hands.reached.map_or(0, |index| (index + 1) % count));
                    None
                }
                code if BACK.contains(&code) => {
                    hands.reached = Some(hands.reached.map_or(count - 1, |index| (index + count - 1) % count));
                    None
                }
                code if ENTER.contains(&code) => hands.reached.map(|index| choices()[index].0).filter(|choice| !matches!(choice, Choice::Solid(_))),
                _ => None,
            },
            _ => None,
        };
        if let Some(choice) = chosen {
            let old = settings;
            choose(&mut settings, choice);
            if settings == old {
                continue; // The slider moved less than a step.
            }
            trouble = settings.save().err().map_or(String::new(), |error| format!("It can't be kept: {error}"));
        }
    }
}

fn main() -> ExitCode {
    client::end("settings", run())
}
