//! terminal [--name NAME] [PROGRAM ARGUMENT ...]: a window with a shell, or
//! another program that needs a terminal, which the desktop then knows by NAME.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use velocity::client::{self, Event, Window};
use velocity::devices::{LEFT_BUTTON, RIGHT_BUTTON};
use velocity::picture::{LETTER_HEIGHT, LETTER_WIDTH};
use velocity::sys;
use velocity::terminal::keys;
use velocity::terminal::paint::{self, MARGIN, Painter};
use velocity::terminal::Terminal;

const TITLE: &str = "Terminal";
const SIZE: (usize, usize) = (80, 24);
/// How many lines a step of the wheel is.
const STEP: isize = 3;

/// While the window is pulled larger or smaller: how long the program has to
/// draw for one size before it's told the next.
const SETTLE: Duration = Duration::from_millis(40);
const DONT_WAIT: i32 = 0o4000;
const NOT_MINE: i32 = 0o400;
const SET_SIZE: u64 = 0x5414;

/// The program's end of the terminal is this one's other end.
fn start(program: &[String], size: (usize, usize)) -> io::Result<File> {
    const PAIR: &str = "/dev/ptmx";
    const NUMBER: u64 = 0x8004_5430;
    const LOCK: u64 = 0x4004_5431;
    const MAKE_MINE: u64 = 0x540E;
    let master = OpenOptions::new().read(true).write(true).custom_flags(DONT_WAIT | NOT_MINE).open(PAIR)?;
    let (mut number, mut off) = (0u32, 0u32);
    unsafe {
        sys::ask(&master, LOCK, &mut off)?;
        sys::ask(&master, NUMBER, &mut number)?;
    }
    set_size(&master, size)?;
    let slave = OpenOptions::new().read(true).write(true).custom_flags(NOT_MINE).open(format!("/dev/pts/{number}"))?;
    let mut command = Command::new(&program[0]);
    command.args(&program[1..]).env("TERM", "xterm-256color").env("COLORTERM", "truecolor");
    command.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
    unsafe {
        command.pre_exec(|| {
            sys::new_session()?;
            sys::tell(&io::stdin(), MAKE_MINE, 0)
        });
    }
    let mut child = command.spawn().map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", program[0])))?;
    // When the program ends so does the window, even if it leaves others
    // behind that have the terminal open.
    std::thread::spawn(move || {
        let _ = child.wait();
        std::process::exit(0);
    });
    Ok(master)
}

fn set_size(master: &File, (width, height): (usize, usize)) -> io::Result<()> {
    let mut size = [height as u16, width as u16, 0, 0];
    unsafe { sys::ask(master, SET_SIZE, &mut size) }
}

struct Session {
    master: File,
    terminal: Terminal,
    /// What the program hasn't taken yet.
    typed: Vec<u8>,
    held: u32,
    place: (usize, usize),
    button: Option<u32>,
}

impl Session {
    fn send(&mut self, bytes: &[u8]) {
        /// Who doesn't read this much isn't going to.
        const MOST: usize = 1 << 16;
        if self.typed.len() < MOST {
            self.typed.extend_from_slice(bytes);
        }
    }

    /// Hand over and take in what there is. False if the program has gone.
    fn exchange(&mut self) -> io::Result<bool> {
        let mut bytes = [0; 8192];
        // (Not for ever: the keys and the screen have their turn too.)
        for _ in 0..16 {
            match self.master.read(&mut bytes) {
                Ok(0) => return Ok(false),
                Ok(count) => self.terminal.write(&bytes[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Ok(false), // EIO: nobody has it open.
            }
        }
        let answers = self.terminal.take_answers();
        self.send(&answers);
        self.flush()
    }

    fn flush(&mut self) -> io::Result<bool> {
        while !self.typed.is_empty() {
            match self.master.write(&self.typed) {
                Ok(count) => drop(self.typed.drain(..count)),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Ok(false),
            }
        }
        Ok(true)
    }

    fn key(&mut self, code: u32) {
        if let Some(pages) = keys::pages(code, self.held) {
            let page = self.terminal.size().1 as isize / 2;
            return self.terminal.look_back(pages * page.max(1));
        }
        let bytes = self.terminal.key(code, self.held);
        if !bytes.is_empty() {
            self.terminal.look_at_end();
            self.send(&bytes);
        }
    }

    fn mouse(&mut self, button: Option<u32>, down: bool, moved: bool) {
        let bytes = self.terminal.mouse(button, down, moved, self.place, self.held);
        self.send(&bytes);
    }

    fn wheel(&mut self, steps: i32) {
        const UP: u32 = 103;
        const DOWN: u32 = 108;
        if self.terminal.wants_mouse() {
            for _ in 0..steps.abs().min(10) {
                self.mouse(Some(if steps > 0 { 64 } else { 65 }), true, false);
            }
        } else if self.terminal.is_other() {
            // Nothing to look back at: it's for the program, as arrows.
            let bytes = self.terminal.key(if steps > 0 { UP } else { DOWN }, 0);
            self.send(&bytes.repeat(steps.unsigned_abs().min(10) as usize * STEP as usize));
        } else {
            self.terminal.look_back(steps as isize * STEP);
        }
    }
}

fn run(program: &[String], name: Option<&str>) -> io::Result<()> {
    let across = |letters: usize, letter: i32| (letters as i32 * letter + MARGIN * 2) as usize;
    let mut window = Window::open(name.unwrap_or(TITLE), across(SIZE.0, LETTER_WIDTH), across(SIZE.1, LETTER_HEIGHT))?;
    if let Some(name) = name {
        window.set_program(name);
    }
    window.set_least(across(20, LETTER_WIDTH) as i32, across(4, LETTER_HEIGHT) as i32);
    let size = paint::fits(window.picture.width, window.picture.height);
    let master = start(program, size)?;
    let mut session = Session { master, terminal: Terminal::new(size.0, size.1), typed: Vec::new(), held: 0, place: (0, 0), button: None };
    let mut painter = Painter::default();
    let (mut in_front, mut there) = (false, true);
    let mut resized = Instant::now() - SETTLE;
    loop {
        let size = paint::fits(window.picture.width, window.picture.height);
        let mut patience = None;
        if size != session.terminal.size() {
            let since = resized.elapsed();
            if since >= SETTLE {
                session.terminal.resize(size.0, size.1);
                set_size(&session.master, session.terminal.size())?;
                resized = Instant::now();
            } else {
                patience = Some(SETTLE - since);
            }
        }
        // Only when the last picture has been shown: what comes faster than
        // the screen isn't drawn.
        if window.is_free() {
            let changed = painter.paint(&mut window.picture, &session.terminal, in_front);
            window.show(changed);
        }
        window.watch(there.then(|| (session.master.as_raw_fd(), !session.typed.is_empty())));
        let Some(event) = window.event(patience)? else { continue };
        match event {
            Event::File => {
                there = session.exchange()?;
                if let Some(title) = session.terminal.take_title() {
                    window.set_title(if title.is_empty() { name.unwrap_or(TITLE) } else { &title });
                }
            }
            Event::Size => {
                painter.forget();
            }
            Event::Held(held) => session.held = held,
            Event::Key(code, true) => session.key(code),
            Event::Front(front) => {
                in_front = front;
                let bytes = session.terminal.front(front);
                session.send(bytes);
            }
            Event::Pointer(x, y) => {
                let at = |place: i32, letter: i32| ((place - MARGIN).max(0) / letter) as usize;
                let place = (at(x, LETTER_WIDTH), at(y, LETTER_HEIGHT));
                if place != std::mem::replace(&mut session.place, place) {
                    session.mouse(session.button, false, true);
                }
            }
            Event::Button(code, down) => {
                let button = match code {
                    code if code == LEFT_BUTTON as u32 => 0,
                    code if code == RIGHT_BUTTON as u32 => 2,
                    _ => 1,
                };
                session.button = down.then_some(button);
                session.mouse(Some(button), down, false);
            }
            Event::Wheel(steps) => session.wheel(steps),
            Event::Close => return Ok(()),
            Event::Key(..) | Event::Away | Event::Free => {}
        }
        if there {
            there = session.flush()?;
        }
    }
}

fn main() -> ExitCode {
    let mut program: Vec<String> = std::env::args().skip(1).collect();
    let mut name = None;
    if program.len() >= 2 && program[0] == "--name" {
        name = program.drain(..2).nth(1);
    }
    if program.is_empty() {
        program = vec![std::env::var("SHELL").unwrap_or("/bin/sh".to_string())];
    }
    client::end("terminal", run(&program, name.as_deref()))
}
