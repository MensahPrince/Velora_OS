//! The screen, the keyboard and the mouse, as the kernel gives them.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use crate::picture::{Area, Picture};
use crate::sys;

fn at(path: &str) -> impl Fn(io::Error) -> io::Error {
    move |error| io::Error::new(error.kind(), format!("{path}: {error}"))
}

/// The whole screen, which is this program's alone until it's dropped, or the
/// program ends in any other way.
pub struct Screen {
    console: File,
    pixels: sys::Mapping,
    pub width: usize,
    pub height: usize,
    /// Bytes from one line to the next.
    pitch: usize,
    red_first: bool,
}

const SET_MODE: u64 = 0x4B3A;
const SET_KEYBOARD: u64 = 0x4B45;

impl Screen {
    pub fn open() -> io::Result<Screen> {
        const PIXELS: &str = "/dev/fb0";
        const CONSOLE: &str = "/dev/tty1";
        const CHANGING: u64 = 0x4600;
        const FIXED: u64 = 0x4602;
        const GRAPHICS: u64 = 1;
        const OFF: u64 = 4;
        let file = OpenOptions::new().read(true).write(true).open(PIXELS).map_err(at(PIXELS))?;
        let (mut changing, mut fixed) = ([0u32; 40], [0u32; 20]);
        unsafe {
            sys::ask(&file, CHANGING, &mut changing).map_err(at(PIXELS))?;
            sys::ask(&file, FIXED, &mut fixed).map_err(at(PIXELS))?;
        }
        let (width, height, pitch) = (changing[0] as usize, changing[1] as usize, fixed[12] as usize);
        if changing[6] != 32 || pitch < width * 4 || pitch % 4 != 0 {
            return Err(io::Error::other(format!("{PIXELS}: not a kind of screen this knows")));
        }
        let pixels = sys::Mapping::shared(&file, pitch * height).map_err(at(PIXELS))?;
        let console = OpenOptions::new().read(true).write(true).custom_flags(0o400).open(CONSOLE).map_err(at(CONSOLE))?;
        sys::tell(&console, SET_MODE, GRAPHICS).map_err(at(CONSOLE))?;
        let screen = Screen { console, pixels, width, height, pitch, red_first: changing[8] == 0 };
        sys::tell(&screen.console, SET_KEYBOARD, OFF).map_err(at(CONSOLE))?;
        Ok(screen)
    }

    /// Show this part of `picture`, which is as big as the screen.
    pub fn show(&mut self, picture: &Picture, area: Area) {
        assert!((picture.width, picture.height) == (self.width, self.height) && self.pitch * self.height <= self.pixels.length());
        let area = area.within(Area::new(0, 0, self.width as i32, self.height as i32));
        for y in area.top..area.bottom {
            let line = &picture.line(y as usize)[area.left as usize..area.right as usize];
            let mut to = unsafe { self.pixels.start().add(y as usize * self.pitch + area.left as usize * 4) as *mut u32 };
            for &pixel in line {
                let pixel = if self.red_first { pixel.swap_bytes() >> 8 } else { pixel };
                unsafe {
                    to.write_volatile(pixel);
                    to = to.add(1);
                }
            }
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        const TEXT: u64 = 0;
        const UNICODE: u64 = 3;
        let _ = sys::tell(&self.console, SET_KEYBOARD, UNICODE);
        let _ = sys::tell(&self.console, SET_MODE, TEXT);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Event {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// The kinds, and some codes, as Linux has them.
pub const SYNC: u16 = 0;
pub const DROPPED: u16 = 3;
pub const KEY: u16 = 1;
pub const MOVE: u16 = 2;
pub const X: u16 = 0;
pub const Y: u16 = 1;
pub const WHEEL: u16 = 8;
/// A place on the screen, each way from 0 to `FARTHEST`.
pub const PLACE: u16 = 3;
pub const FARTHEST: i32 = 32767;
pub const LEFT_BUTTON: u16 = 0x110;
pub const RIGHT_BUTTON: u16 = 0x111;
pub const ESCAPE: u16 = 1;

/// The keyboard, the mouse, or a tablet or touch screen.
pub struct Input {
    file: File,
}

impl Input {
    pub fn keyboard() -> io::Result<Input> {
        Input::open("/dev/input/event0")
    }
    pub fn mouse() -> io::Result<Input> {
        Input::open("/dev/input/event1")
    }
    pub fn tablet() -> io::Result<Input> {
        Input::open("/dev/input/event2")
    }

    fn open(path: &str) -> io::Result<Input> {
        const DONT_WAIT: i32 = 0o4000;
        Ok(Input { file: OpenOptions::new().read(true).custom_flags(DONT_WAIT).open(path).map_err(at(path))? })
    }

    pub fn descriptor(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// What happened since the last time.
    pub fn events(&mut self) -> io::Result<Vec<Event>> {
        const SIZE: usize = 24;
        let mut events = Vec::new();
        let mut bytes = [0; SIZE * 64];
        loop {
            let count = match self.file.read(&mut bytes) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(events),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            events.extend(bytes[..count].chunks_exact(SIZE).map(|event| Event {
                kind: u16::from_le_bytes([event[16], event[17]]),
                code: u16::from_le_bytes([event[18], event[19]]),
                value: i32::from_le_bytes([event[20], event[21], event[22], event[23]]),
            }));
            if count < bytes.len() {
                return Ok(events);
            }
        }
    }
}
