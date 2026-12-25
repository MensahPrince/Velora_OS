//! velocity [PROGRAM ...]: Velora's desktop. It starts the programs, or a
//! terminal, and goes on until somebody leaves it: by its menu, or with
//! Ctrl+Alt+Backspace.

use std::fs::{self, DirBuilder};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

use velocity::devices::{self, Event, Input, Screen};
use velocity::picture::{Area, Picture};
use velocity::programs;
use velocity::server::{self, Desktop, Output, Status, Wish};
use velocity::settings::{self, Settings};
use velocity::{clock, sys};

const SOCKET: &str = "wayland-0";
const TERMINAL: &str = "/bin/terminal";

struct Devices {
    keyboard: Input,
    mouse: Input,
    tablet: Input,
    size: (usize, usize),
    /// Tells that something was written where the settings and the programs'
    /// descriptions are.
    files: File,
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
        let mut all = [&self.keyboard, &self.mouse, &self.tablet].map(Input::descriptor).to_vec();
        all.push(self.files.as_raw_fd());
        all
    }

    fn events(&mut self, desktop: &mut Desktop) -> io::Result<bool> {
        for events in [self.keyboard.events()?, self.mouse.events()?, self.tablet.events()?] {
            self.pass_on(desktop, &events);
        }
        // (What exactly doesn't matter.)
        let (mut told, mut news) = ([0; 4096], false);
        while matches!(self.files.read(&mut told), Ok(1..)) {
            news = true;
        }
        if news {
            read_files(desktop);
        }
        Ok(true)
    }
}

fn read_files(desktop: &mut Desktop) {
    desktop.set(Settings::load());
    desktop.programs = programs::find();
}

/// How full the battery is, in hundredths, and whether it's on the mains. With
/// several, all together.
fn battery() -> Option<(u32, bool)> {
    const PLACE: &str = "/sys/class/power_supply";
    let (mut sum, mut count, mut mains) = (0, 0, false);
    for place in fs::read_dir(PLACE).ok()?.flatten().map(|entry| entry.path()) {
        let read = |name: &str| fs::read_to_string(place.join(name)).map(|text| text.trim().to_string()).unwrap_or_default();
        match read("type").as_str() {
            "Mains" => mains |= read("online") == "1",
            // (Not a wireless mouse's.)
            "Battery" if read("scope") != "Device" => {
                if let Ok(percent) = read("capacity").parse::<u32>() {
                    (sum, count) = (sum + percent.min(100), count + 1);
                }
                mains |= read("status") == "Charging";
            }
            _ => {}
        }
    }
    (count > 0).then(|| (sum / count, mains))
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
    fn start(&mut self, words: &[String]) {
        let [program, rest @ ..] = words else { return };
        let mut command = Command::new(program);
        command.args(rest).env("XDG_RUNTIME_DIR", &self.place).env("WAYLAND_DISPLAY", SOCKET).stdin(Stdio::null());
        // At home, where a person's files are.
        if let Some(home) = std::env::var_os("HOME").filter(|home| Path::new(home).is_dir()) {
            command.current_dir(home);
        }
        let started = command.spawn();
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
    let settings = settings::place();
    let place = settings.parent().unwrap_or(Path::new("/"));
    let _ = fs::create_dir_all(place);
    let mut watched = vec![place];
    watched.extend(programs::PLACES.map(Path::new));
    let files = sys::watch(&watched)?;
    read_files(&mut desktop);
    programs.iter().for_each(|program| started.start(std::slice::from_ref(program)));
    let mut asked: Option<Instant> = None;
    let mut power = None;
    desktop.run(&listener, &mut Devices { keyboard, mouse, tablet, size, files }, &mut OnScreen(screen), |desktop| {
        for wish in std::mem::take(&mut desktop.wishes) {
            match wish {
                Wish::Start(words) => started.start(&words),
                Wish::Terminal => started.start(&[TERMINAL.to_string()]),
                Wish::Restart => started.start(&["/bin/reboot".to_string()]),
                Wish::TurnOff => started.start(&["/bin/poweroff".to_string()]),
                Wish::Leave => return Ok(false),
            }
        }
        if asked.is_none_or(|when| when.elapsed() >= Duration::from_secs(5)) {
            (asked, power) = (Some(Instant::now()), battery());
        }
        let seconds = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        let settings = desktop.settings();
        desktop.status = Status { clock: clock::text(seconds as i64, settings.zone, settings.twelve_hours), battery: power };
        // (So that none is left behind as a zombie.)
        started.running.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        Ok(true)
    })
}

fn main() -> ExitCode {
    let mut programs: Vec<String> = std::env::args().skip(1).collect();
    if programs.is_empty() {
        programs = vec![TERMINAL.to_string()];
    }
    match run(&programs) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("velocity: {error}");
            ExitCode::FAILURE
        }
    }
}
