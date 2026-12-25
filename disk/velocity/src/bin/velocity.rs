//! velocity [PROGRAM ...]: Velora's desktop. It starts the programs, or two
//! windows to draw in, and goes on until Ctrl+Alt+Backspace.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};

use velocity::devices::{self, Event, Input, Screen};
use velocity::picture::{Area, Picture};
use velocity::server::{self, Desktop, Output};

const SOCKET: &str = "wayland-0";
const DRAWPAD: &str = "/bin/drawpad";

struct Devices {
    keyboard: Input,
    mouse: Input,
    tablet: Input,
    size: (usize, usize),
}

impl Devices {
    fn pass_on(&self, desktop: &mut Desktop, events: &[Event]) {
        let (mut x, mut y) = (0, 0);
        let mut place = [None; 2];
        for event in events {
            match (event.kind, event.code) {
                (devices::MOVE, devices::X) => x += event.value,
                (devices::MOVE, devices::Y) => y += event.value,
                (devices::MOVE, devices::WHEEL) => desktop.wheel(event.value),
                (devices::PLACE, way @ (devices::X | devices::Y)) => {
                    let size = if way == devices::X { self.size.0 } else { self.size.1 } as i64;
                    place[way as usize] = Some((event.value as i64 * (size - 1) / devices::FARTHEST as i64) as i32);
                    // At once: a button pressed there comes next.
                    if let [Some(x), Some(y)] = place {
                        desktop.move_to(x, y);
                    }
                }
                (devices::SYNC, devices::DROPPED) => desktop.lost_track(),
                (devices::SYNC, _) if (x, y) != (0, 0) => {
                    desktop.move_by(x, y);
                    (x, y) = (0, 0);
                }
                // (2 is a key that's held, which programs count themselves.)
                (devices::KEY, code) if event.value != 2 => {
                    if code >= devices::LEFT_BUTTON {
                        desktop.button(code as u32, event.value == 1);
                    } else {
                        desktop.key(code as u32, event.value == 1);
                    }
                }
                _ => {}
            }
        }
    }
}

impl server::Input for Devices {
    fn descriptors(&self) -> Vec<RawFd> {
        [&self.keyboard, &self.mouse, &self.tablet].map(Input::descriptor).to_vec()
    }

    fn events(&mut self, desktop: &mut Desktop) -> io::Result<bool> {
        for events in [self.keyboard.events()?, self.mouse.events()?, self.tablet.events()?] {
            self.pass_on(desktop, &events);
        }
        Ok(true)
    }
}

struct OnScreen(Screen);

impl Output for OnScreen {
    fn show(&mut self, picture: &Picture, area: Area) {
        self.0.show(picture, area);
    }
}

/// A directory for the socket, which nobody else can put something in.
fn place() -> io::Result<PathBuf> {
    let who = fs::metadata("/proc/self")?.uid();
    let place = PathBuf::from(format!("/tmp/velocity-{who}"));
    match DirBuilder::new().mode(0o700).create(&place) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let about = fs::symlink_metadata(&place)?;
    if !about.is_dir() || about.uid() != who || about.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!("{}: it isn't this user's alone", place.display())));
    }
    Ok(place)
}

fn listen(place: &Path) -> io::Result<UnixListener> {
    let socket = place.join(SOCKET);
    if UnixStream::connect(&socket).is_ok() {
        return Err(io::Error::other("it's running already"));
    }
    // (Left by one that was ended.)
    let _ = fs::remove_file(&socket);
    UnixListener::bind(&socket)
}

struct Programs {
    place: PathBuf,
    running: Vec<Child>,
}

impl Programs {
    fn start(&mut self, program: &str) {
        let started = Command::new(program).env("XDG_RUNTIME_DIR", &self.place).env("WAYLAND_DISPLAY", SOCKET).stdin(Stdio::null()).spawn();
        match started {
            Ok(child) => self.running.push(child),
            Err(error) => eprintln!("velocity: {program}: {error}"),
        }
    }
}

fn run(programs: &[String]) -> io::Result<()> {
    let place = place()?;
    let listener = listen(&place)?;
    let (keyboard, mouse, tablet) = (Input::keyboard()?, Input::mouse()?, Input::tablet()?);
    let screen = Screen::open()?;
    let size = (screen.width, screen.height);
    let mut desktop = Desktop::new(size.0, size.1);
    let mut started = Programs { place, running: Vec::new() };
    programs.iter().for_each(|program| started.start(program));
    desktop.run(&listener, &mut Devices { keyboard, mouse, tablet, size }, &mut OnScreen(screen), |desktop| {
        if std::mem::take(&mut desktop.wants_more) {
            started.start(DRAWPAD);
        }
        // (So that none is left behind as a zombie.)
        started.running.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        Ok(())
    })
}

fn main() -> ExitCode {
    let mut programs: Vec<String> = std::env::args().skip(1).collect();
    if programs.is_empty() {
        programs = vec![DRAWPAD.to_string(); 2];
    }
    match run(&programs) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("velocity: {error}");
            ExitCode::FAILURE
        }
    }
}
