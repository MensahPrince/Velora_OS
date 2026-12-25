//! pointer: tries the screen, the mouse and the keyboard, before there's a
//! desktop. An arrow follows the mouse; the left button draws, the right one
//! wipes the screen, and the wheel changes the brush. What comes from the
//! devices is shown in the corner, so that a photo of it says what works.
//!
//! `pointer hang` stops listening after a second, and `pointer crash`
//! crashes, to see the text screen come back.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use velocity::devices::{self, Event, Input, Screen};
use velocity::picture::{Area, LETTER_HEIGHT, LETTER_WIDTH, Picture, draw_pointer};
use velocity::sys;

const COLOURS: [u32; 6] = [0xFF5F57, 0xFEBC2E, 0x28C840, 0x4DA3FF, 0xC58CFF, 0xF4F4F4];
const HELP: &str = "Move the mouse. Left button: draw. Right button: wipe. Wheel: brush. Esc: end.";

/// Evening, from the top down.
fn paint_background(picture: &mut Picture) {
    let height = picture.height;
    for y in 0..height {
        let mix = |from: usize, to: usize| ((from * (height - y) + to * y) / height) as u32;
        let colour = mix(0x1B, 0x5A) << 16 | mix(0x24, 0x3F) << 8 | mix(0x4A, 0x73);
        picture.line_mut(y).fill(colour);
    }
    let left = (picture.width as i32 - HELP.len() as i32 * LETTER_WIDTH) / 2;
    picture.text(left, 24, HELP, 0xE8E8F0);
}

#[derive(Default)]
struct Seen {
    movements: u32,
    presses: u32,
    steps: i32,
    key: Option<Event>,
}

struct Board {
    screen: Screen,
    /// Everything but the pointer and the words in the corner.
    drawing: Picture,
    shown: Picture,
    /// What's been drawn since `shown` was made.
    changed: Area,
    /// Where `shown` has the words and the pointer over the drawing.
    over: [Area; 2],
    x: i32,
    y: i32,
    drawing_now: bool,
    brush: usize,
    seen: Seen,
}

impl Board {
    fn new() -> std::io::Result<Board> {
        let screen = Screen::open()?;
        let mut drawing = Picture::new(screen.width, screen.height);
        paint_background(&mut drawing);
        let (x, y) = (screen.width as i32 / 2, screen.height as i32 / 2);
        Ok(Board {
            shown: drawing.clone(),
            changed: drawing.whole(),
            over: [Area::NONE; 2],
            screen, drawing, x, y,
            drawing_now: false,
            brush: 3,
            seen: Seen::default(),
        })
    }

    fn radius(&self) -> i32 {
        2 + self.brush as i32
    }

    /// Move there, with a line if the button is down.
    fn go_to(&mut self, x: i32, y: i32) {
        let x = x.clamp(0, self.screen.width as i32 - 1);
        let y = y.clamp(0, self.screen.height as i32 - 1);
        if self.drawing_now {
            let steps = (x - self.x).abs().max((y - self.y).abs()).max(1);
            for step in 0..=steps {
                let between = |from: i32, to: i32| from + (to - from) * step / steps;
                let colour = COLOURS[self.brush % COLOURS.len()];
                let spot = self.drawing.disc(between(self.x, x), between(self.y, y), self.radius(), colour);
                self.changed = self.changed.with(spot);
            }
        }
        (self.x, self.y) = (x, y);
    }

    /// False if it's to end.
    fn handle(&mut self, events: &[Event]) -> bool {
        let (mut x, mut y) = (0, 0);
        let mut place = [None; 2];
        for event in events {
            match (event.kind, event.code) {
                (devices::MOVE, devices::X) => x += event.value,
                (devices::MOVE, devices::Y) => y += event.value,
                (devices::MOVE, devices::WHEEL) => {
                    self.seen.steps += event.value;
                    self.brush = (self.brush as i32 + event.value).clamp(0, 30) as usize;
                }
                (devices::PLACE, way @ (devices::X | devices::Y)) => {
                    let size = if way == devices::X { self.screen.width } else { self.screen.height } as i64;
                    place[way as usize] = Some((event.value as i64 * (size - 1) / devices::FARTHEST as i64) as i32);
                    // At once: a button pressed there comes next.
                    if let [Some(x), Some(y)] = place
                        && (x, y) != (self.x, self.y)
                    {
                        self.seen.movements += 1;
                        self.go_to(x, y);
                    }
                }
                (devices::SYNC, devices::DROPPED) => self.drawing_now = false,
                (devices::SYNC, _) => {
                    if (x, y) != (0, 0) {
                        self.seen.movements += 1;
                        self.go_to(self.x + x, self.y + y);
                        (x, y) = (0, 0);
                    }
                }
                (devices::KEY, code) => {
                    if code == devices::ESCAPE && event.value == 1 {
                        return false;
                    }
                    self.seen.presses += (event.value == 1) as u32;
                    self.seen.key = Some(*event);
                    match code {
                        devices::LEFT_BUTTON => {
                            self.drawing_now = event.value != 0;
                            self.go_to(self.x, self.y); // a dot, at least
                        }
                        devices::RIGHT_BUTTON if event.value == 1 => {
                            paint_background(&mut self.drawing);
                            self.changed = self.drawing.whole();
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        true
    }

    fn show(&mut self) {
        let old = [std::mem::replace(&mut self.changed, Area::NONE), self.over[0], self.over[1]];
        for area in old {
            self.shown.copy(&self.drawing, area);
        }
        let key = self.seen.key.map_or("none".to_string(), |event| {
            format!("{} {}", event.code, ["up", "down", "held"].get(event.value as usize).unwrap_or(&"?"))
        });
        let words = format!(
            "{}x{}  at {},{}  movements {}  presses {}  wheel {}  last key {key}",
            self.screen.width, self.screen.height, self.x, self.y, self.seen.movements, self.seen.presses, self.seen.steps,
        );
        let (left, top) = (16, self.screen.height as i32 - LETTER_HEIGHT - 16);
        let words = self.shown.text(left, top, &words, 0xE8E8F0);
        let pointer = draw_pointer(&mut self.shown, self.x, self.y);
        self.over = [words, pointer];
        // Only once it's all in place, or the pointer would flicker.
        for area in old.into_iter().chain(self.over) {
            self.screen.show(&self.shown, area);
        }
    }
}

fn run(trouble: Option<&str>) -> std::io::Result<()> {
    let (mut keyboard, mut mouse, mut tablet) = (Input::keyboard()?, Input::mouse()?, Input::tablet()?);
    let mut board = Board::new()?;
    board.show();
    let start = Instant::now();
    loop {
        if trouble.is_some() && start.elapsed() > Duration::from_secs(1) {
            match trouble {
                Some("crash") => unsafe { std::ptr::without_provenance_mut::<u8>(8).write_volatile(0) },
                _ => loop {
                    std::thread::sleep(Duration::from_secs(1000));
                },
            }
        }
        let files = [keyboard.descriptor(), mouse.descriptor(), tablet.descriptor()].map(|fd| (fd, false));
        let found = sys::wait(&files, trouble.map(|_| 100))?;
        let (typed, moved, placed) = (found[0], found[1], found[2]);
        if typed && !board.handle(&keyboard.events()?) || moved && !board.handle(&mouse.events()?) || placed && !board.handle(&tablet.events()?) {
            return Ok(());
        }
        if typed || moved || placed {
            board.show();
        }
    }
}

fn main() -> ExitCode {
    let trouble = std::env::args().nth(1);
    if !matches!(trouble.as_deref(), None | Some("hang" | "crash")) {
        eprintln!("usage: pointer [hang | crash]    try the screen, the mouse and the keyboard");
        return ExitCode::from(2);
    }
    match run(trouble.as_deref()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pointer: {error}");
            ExitCode::FAILURE
        }
    }
}
