//! For programs that have a window. It has a picture to draw on, and says
//! what the mouse and the keyboard do there.
//!
//! The frame around it is the desktop's.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, PipeReader, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::picture::{Area, Picture};
use crate::protocol::*;
use crate::sys;
use crate::wire::{Arguments, Message, Reader, Wire};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Event {
    /// It has another size, and so a new, empty picture.
    Size,
    /// The pointer is here now; or not over it any more.
    Pointer(i32, i32),
    Away,
    /// Mouse buttons and keys, by Linux's numbers, and whether they're down.
    Button(u32, bool),
    /// (While one is held it goes down again and again.)
    Key(u32, bool),
    /// Shift and the like, as the bits in `terminal::keys`.
    Held(u32),
    /// Up is more than 0.
    Wheel(i32),
    /// The keys go to it, or don't any more.
    Front(bool),
    Close,
    /// The file that's watched is ready.
    File,
    /// What was asked for with `paste` is there: see `pasted`.
    Pasted,
    /// The last picture has been shown, after `is_free` said no.
    Free,
}

const REPEAT_AFTER: Duration = Duration::from_millis(400);
const REPEAT_EVERY: Duration = Duration::from_millis(33);
/// Shift, Control, Alt, the Windows key and those that lock: these don't
/// repeat.
const STAY_DOWN: [u32; 11] = [29, 97, 42, 54, 56, 100, 125, 126, 58, 69, 70];

// What it has with the desktop.
const REGISTRY: u32 = 2;
const COMPOSITOR: u32 = 3;
const MEMORY: u32 = 4;
const SEAT: u32 = 5;
const BASE: u32 = 6;
const FRAMES: u32 = 7;
const SURFACE: u32 = 8;
const XDG_SURFACE: u32 = 9;
const TOPLEVEL: u32 = 10;
const FRAME: u32 = 11;
const POINTER: u32 = 12;
const KEYBOARD: u32 = 13;
const DATA_MANAGER: u32 = 14;
const DATA_DEVICE: u32 = 15;
const FIRST_FREE: u32 = 16;

/// The longest text that's pasted.
const LONGEST_PASTE: usize = 16 << 20;

pub struct Window {
    wire: Wire,
    pub picture: Picture,
    /// What's to be shown of it.
    changed: Area,
    memory: Option<Memory>,
    events: VecDeque<Event>,
    /// Numbers that nothing has now, and the first that nothing ever had.
    free: Vec<u32>,
    next: u32,
    /// The size to have from the next configuration on.
    size: (i32, i32),
    /// The desktop has asked for something that it hasn't seen done yet.
    asked: Option<u32>,
    /// The desktop will tell when it's time for the next picture.
    called: Option<u32>,
    tell_when_free: bool,
    watched: Option<(RawFd, bool)>,
    /// The key that's held, and when it goes down again.
    repeating: Option<(u32, Instant)>,
    /// The number of the last key or button.
    serial: u32,
    /// What it copied, which others may still ask for. The last one is what's
    /// there to be pasted, until the desktop says that it isn't any more.
    copied: Vec<(u32, Arc<str>)>,
    /// What the desktop has to paste, by its numbers, and the best kind of
    /// text that it can be had as. And which of them counts.
    offers: Vec<(u32, Option<usize>)>,
    offer: Option<u32>,
    /// What's coming, and what has come.
    pasting: Option<(PipeReader, Vec<u8>)>,
    pasted: String,
}

/// What's shared with the desktop: two pictures, one of which it may be
/// looking at.
struct Memory {
    file: File,
    size: (usize, usize),
    pool: u32,
    /// The number of each, whether it's with the desktop, and what it lacks.
    buffers: [(u32, bool, Area); 2],
}

/// Where the desktop is.
pub fn address() -> io::Result<PathBuf> {
    let named = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let display = PathBuf::from(named("WAYLAND_DISPLAY").ok_or_else(|| io::Error::other("this needs a desktop: start it from Velocity"))?);
    let place = named("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_default();
    Ok(place.join(display))
}

/// How a program ends. That the desktop has gone is no fault of its.
pub fn end(name: &str, result: io::Result<()>) -> ExitCode {
    match result {
        Err(error) if error.kind() != io::ErrorKind::ConnectionAborted => {
            eprintln!("{name}: {error}");
            ExitCode::FAILURE
        }
        _ => ExitCode::SUCCESS,
    }
}

impl Window {
    /// Open a window with an inside of this size, if the desktop has nothing
    /// against it.
    pub fn open(title: &str, width: usize, height: usize) -> io::Result<Window> {
        let mut window = Window {
            wire: Wire::new(UnixStream::connect(address()?)?)?,
            picture: Picture::new(width, height),
            changed: Area::NONE,
            memory: None,
            events: VecDeque::new(),
            free: Vec::new(),
            next: FIRST_FREE,
            size: (width as i32, height as i32),
            asked: None,
            called: None,
            tell_when_free: false,
            watched: None,
            repeating: None,
            serial: 0,
            copied: Vec::new(),
            offers: Vec::new(),
            offer: None,
            pasting: None,
            pasted: String::new(),
        };
        window.wire.say(DISPLAY, display::GET_REGISTRY, Arguments::new().number(REGISTRY));
        let all = window.number();
        window.wire.say(DISPLAY, display::SYNC, Arguments::new().number(all));
        // What's there, until the desktop says that it's all.
        const WANTED: [(&str, u32, u32); 6] = [
            (compositor::NAME, COMPOSITOR, 4),
            (shm::NAME, MEMORY, 1),
            (seat::NAME, SEAT, 5),
            (wm_base::NAME, BASE, 1),
            (decoration_manager::NAME, FRAMES, 1),
            (data_device_manager::NAME, DATA_MANAGER, 1),
        ];
        let mut found = 0;
        'all: loop {
            for message in window.wait(None)? {
                let mut arguments = Reader(&message.body);
                if (message.object, message.code) == (all, callback::DONE) {
                    break 'all;
                }
                if (message.object, message.code) == (REGISTRY, registry::GLOBAL)
                    && let (Some(number), Some(name), Some(version)) = (arguments.number(), arguments.text(), arguments.number())
                    && let Some((name, id, wanted)) = WANTED.iter().find(|(wanted, ..)| *wanted == name)
                {
                    found += 1;
                    window.wire.say(REGISTRY, registry::BIND, Arguments::new().number(number).text(name).number(version.min(*wanted)).number(*id));
                }
            }
        }
        if found != WANTED.len() {
            return Err(io::Error::other("the desktop lacks something this needs"));
        }
        let number = |value: u32| Arguments::new().number(value);
        window.wire.say(SEAT, seat::GET_POINTER, number(POINTER));
        window.wire.say(SEAT, seat::GET_KEYBOARD, number(KEYBOARD));
        window.wire.say(DATA_MANAGER, data_device_manager::GET_DATA_DEVICE, number(DATA_DEVICE).number(SEAT));
        window.wire.say(COMPOSITOR, compositor::CREATE_SURFACE, number(SURFACE));
        window.wire.say(BASE, wm_base::GET_XDG_SURFACE, number(XDG_SURFACE).number(SURFACE));
        window.wire.say(XDG_SURFACE, xdg_surface::GET_TOPLEVEL, number(TOPLEVEL));
        window.wire.say(FRAMES, decoration_manager::GET_TOPLEVEL_DECORATION, number(FRAME).number(TOPLEVEL));
        window.set_title(title);
        // (Its program's name, by which the desktop knows it.)
        let program = std::env::args().next().unwrap_or_default();
        window.set_program(program.rsplit('/').next().unwrap_or(""));
        window.wire.say(SURFACE, surface::COMMIT, Arguments::new());
        while window.asked.is_none() {
            for message in window.wait(None)? {
                window.hear(&message)?;
            }
        }
        Ok(window)
    }

    fn number(&mut self) -> u32 {
        self.free.pop().unwrap_or_else(|| {
            self.next += 1;
            self.next - 1
        })
    }

    pub fn set_title(&mut self, title: &str) {
        self.wire.say(TOPLEVEL, toplevel::SET_TITLE, Arguments::new().text(title));
    }

    pub fn set_program(&mut self, name: &str) {
        self.wire.say(TOPLEVEL, toplevel::SET_APP_ID, Arguments::new().text(name));
    }

    pub fn set_least(&mut self, width: i32, height: i32) {
        self.wire.say(TOPLEVEL, toplevel::SET_MIN_SIZE, Arguments::new().signed(width).signed(height));
    }

    pub fn set_most(&mut self, width: i32, height: i32) {
        self.wire.say(TOPLEVEL, toplevel::SET_MAX_SIZE, Arguments::new().signed(width).signed(height));
    }

    /// Have `area` of the picture shown, soon.
    pub fn show(&mut self, area: Area) {
        self.changed = self.changed.with(area.within(self.picture.whole()));
    }

    /// Whether a new picture would be shown at once. If not, `Event::Free`
    /// says when.
    pub fn is_free(&mut self) -> bool {
        self.tell_when_free = self.called.is_some();
        !self.tell_when_free
    }

    /// Have `text` there for anybody to paste.
    pub fn copy(&mut self, text: &str) {
        let source = self.number();
        self.wire.say(DATA_MANAGER, data_device_manager::CREATE_DATA_SOURCE, Arguments::new().number(source));
        for kind in data_offer::TEXTS {
            self.wire.say(source, data_source::OFFER, Arguments::new().text(kind));
        }
        self.wire.say(DATA_DEVICE, data_device::SET_SELECTION, Arguments::new().number(source).number(self.serial));
        self.copied.push((source, text.into()));
    }

    /// Get the text that was copied last, here or elsewhere: when it has come,
    /// if there's any, `Event::Pasted` says so.
    pub fn paste(&mut self) -> io::Result<()> {
        self.pasting = None;
        if let Some((_, text)) = self.copied.last() {
            self.pasted = text.to_string();
            self.events.push_back(Event::Pasted);
            return Ok(());
        }
        let kind = self.offers.iter().find(|(number, _)| Some(*number) == self.offer).and_then(|(number, kind)| Some((*number, (*kind)?)));
        if let Some((offer, kind)) = kind {
            let (from, to) = io::pipe()?;
            self.wire.say(offer, data_offer::RECEIVE, Arguments::new().text(data_offer::TEXTS[kind]).file(to.into()));
            self.pasting = Some((from, Vec::new()));
        }
        Ok(())
    }

    pub fn pasted(&mut self) -> String {
        std::mem::take(&mut self.pasted)
    }

    /// Take in more of what's pasted.
    fn take_paste(&mut self) {
        let Some((from, text)) = &mut self.pasting else { return };
        let mut bytes = [0; 16384];
        match from.read(&mut bytes) {
            Ok(count @ 1..) if text.len() + count <= LONGEST_PASTE => text.extend_from_slice(&bytes[..count]),
            Ok(0) => {
                self.pasted = String::from_utf8_lossy(text).into_owned();
                self.pasting = None;
                self.events.push_back(Event::Pasted);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            _ => self.pasting = None,
        }
    }

    /// Wait for this file too, until there's something to read, or also until
    /// it can take more.
    pub fn watch(&mut self, file: Option<(RawFd, bool)>) {
        self.watched = file;
    }

    /// The next thing that happens. None if there's nothing for `patience`.
    pub fn event(&mut self, patience: Option<Duration>) -> io::Result<Option<Event>> {
        let until = patience.map(|time| Instant::now() + time);
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            self.present()?;
            let left = until.map(|until| until.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                self.wire.send()?;
                return Ok(None);
            }
            for message in self.wait(left)? {
                self.hear(&message)?;
            }
            // (After what came: that may say that it was let go.)
            if let Some((code, when)) = &mut self.repeating
                && Instant::now() >= *when
            {
                *when = Instant::now() + REPEAT_EVERY;
                self.events.push_back(Event::Key(*code, true));
            }
        }
    }

    fn wait(&mut self, patience: Option<Duration>) -> io::Result<Vec<Message>> {
        self.wire.send()?;
        let mut files = vec![(self.wire.descriptor(), self.wire.is_full())];
        files.extend(self.watched);
        files.extend(self.pasting.iter().map(|(from, _)| (from.as_raw_fd(), false)));
        let repeat = self.repeating.map(|(_, when)| when.saturating_duration_since(Instant::now()));
        let patience = [patience, repeat].into_iter().flatten().min();
        let ready = sys::wait(&files, patience.map(|time| time.as_millis() as u32 + 1))?;
        if self.watched.is_some() && ready[1] {
            self.events.push_back(Event::File);
        }
        if self.pasting.is_some() && ready.last() == Some(&true) {
            self.take_paste();
        }
        let there = self.wire.receive()?;
        let messages = self.wire.messages()?;
        if !there && messages.is_empty() {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the desktop has gone"));
        }
        Ok(messages)
    }

    /// Hand the picture over, if there's something new and it's time for it.
    fn present(&mut self) -> io::Result<()> {
        if self.called.is_some() || self.changed.is_empty() && self.asked.is_none() {
            return Ok(());
        }
        let size = (self.picture.width, self.picture.height);
        if self.memory.as_ref().is_none_or(|memory| memory.size != size) {
            self.share(size)?;
        }
        let Some(memory) = &mut self.memory else { return Ok(()) };
        let changed = std::mem::replace(&mut self.changed, Area::NONE);
        memory.buffers.iter_mut().for_each(|(_, _, lacks)| *lacks = lacks.with(changed));
        let Some(which) = memory.buffers.iter().position(|(_, taken, _)| !taken) else {
            self.changed = changed;
            return Ok(());
        };
        let (buffer, taken, lacks) = &mut memory.buffers[which];
        *taken = true;
        let area = std::mem::replace(lacks, Area::NONE);
        let mut line = Vec::new();
        for y in area.top..area.bottom {
            line.clear();
            line.extend(self.picture.line(y as usize)[area.left as usize..area.right as usize].iter().flat_map(|pixel| pixel.to_le_bytes()));
            let at = ((which * size.1 + y as usize) * size.0 + area.left as usize) * 4;
            memory.file.write_all_at(&line, at as u64)?;
        }
        let buffer = *buffer;
        if let Some(serial) = self.asked.take() {
            self.wire.say(XDG_SURFACE, xdg_surface::ACK_CONFIGURE, Arguments::new().number(serial));
        }
        self.wire.say(SURFACE, surface::ATTACH, Arguments::new().number(buffer).signed(0).signed(0));
        // (It has the last picture still, whichever buffer that was in.)
        let words = Arguments::new().signed(changed.left).signed(changed.top).signed(changed.width()).signed(changed.height());
        self.wire.say(SURFACE, surface::DAMAGE_BUFFER, words);
        let call = self.number();
        self.wire.say(SURFACE, surface::FRAME, Arguments::new().number(call));
        self.called = Some(call);
        self.wire.say(SURFACE, surface::COMMIT, Arguments::new());
        self.wire.send()
    }

    /// Get memory for pictures of this size.
    fn share(&mut self, size: (usize, usize)) -> io::Result<()> {
        if let Some(old) = self.memory.take() {
            for (buffer, ..) in old.buffers {
                self.wire.say(buffer, buffer::DESTROY, Arguments::new());
            }
            self.wire.say(old.pool, pool::DESTROY, Arguments::new());
        }
        let one = size.0 * size.1 * 4;
        let file = sys::shared_memory(c"window", one * 2)?;
        let (pool, numbers) = (self.number(), [self.number(), self.number()]);
        self.wire.say(MEMORY, shm::CREATE_POOL, Arguments::new().number(pool).file(file.try_clone()?.into()).number(one as u32 * 2));
        for (which, number) in numbers.into_iter().enumerate() {
            let words = Arguments::new().number(number).number((one * which) as u32).number(size.0 as u32).number(size.1 as u32);
            self.wire.say(pool, pool::CREATE_BUFFER, words.number(size.0 as u32 * 4).number(shm::XRGB));
        }
        self.changed = self.picture.whole();
        self.memory = Some(Memory { file, size, pool, buffers: numbers.map(|number| (number, false, Area::NONE)) });
        Ok(())
    }

    fn hear(&mut self, message: &Message) -> io::Result<()> {
        self.understand(message).unwrap_or_else(|| Err(io::Error::other("the desktop said something odd")))
    }

    fn understand(&mut self, message: &Message) -> Option<io::Result<()>> {
        const DOWN: u32 = 1;
        let mut words = Reader(&message.body);
        match (message.object, message.code) {
            (DISPLAY, display::ERROR) => {
                let (object, code, text) = (words.number()?, words.number()?, words.text()?);
                return Some(Err(io::Error::other(format!("the desktop objects: {text} (object {object}, {code})"))));
            }
            (DISPLAY, display::DELETE_ID) => {
                let id = words.number()?;
                if self.called == Some(id) {
                    self.called = None;
                    if std::mem::take(&mut self.tell_when_free) {
                        self.events.push_back(Event::Free);
                    }
                }
                self.free.push(id);
            }
            (BASE, wm_base::PING) => self.wire.say(BASE, wm_base::PONG, Arguments::new().number(words.number()?)),
            (TOPLEVEL, toplevel::CONFIGURE) => {
                let (width, height) = (words.signed()?, words.signed()?);
                if width > 0 && height > 0 {
                    self.size = (width, height);
                }
            }
            (TOPLEVEL, toplevel::CLOSE) => self.events.push_back(Event::Close),
            (XDG_SURFACE, xdg_surface::CONFIGURE) => {
                self.asked = Some(words.number()?);
                let size = (self.size.0 as usize, self.size.1 as usize);
                if size != (self.picture.width, self.picture.height) {
                    self.picture = Picture::new(size.0, size.1);
                    self.changed = self.picture.whole();
                    self.events.retain(|event| *event != Event::Size);
                    self.events.push_back(Event::Size);
                }
            }
            (POINTER, code @ (pointer::ENTER | pointer::MOTION)) => {
                words.number()?;
                if code == pointer::ENTER {
                    words.number()?;
                }
                let (x, y) = (words.fraction()?, words.fraction()?);
                self.events.push_back(Event::Pointer(x as i32, y as i32));
            }
            (POINTER, pointer::LEAVE) => self.events.push_back(Event::Away),
            (POINTER, pointer::BUTTON) => {
                let (serial, _, code, state) = (words.number()?, words.number()?, words.number()?, words.number()?);
                self.serial = serial;
                self.events.push_back(Event::Button(code, state == DOWN));
            }
            (POINTER, pointer::AXIS_DISCRETE) => {
                let (_, steps) = (words.number()?, words.signed()?);
                self.events.push_back(Event::Wheel(-steps));
            }
            (KEYBOARD, keyboard::KEYMAP) => drop(self.wire.file()),
            (KEYBOARD, keyboard::ENTER) => self.events.push_back(Event::Front(true)),
            (KEYBOARD, keyboard::LEAVE) => {
                self.repeating = None;
                self.events.push_back(Event::Front(false));
            }
            (KEYBOARD, keyboard::MODIFIERS) => {
                let (_, down, _, locked) = (words.number()?, words.number()?, words.number()?, words.number()?);
                self.events.push_back(Event::Held(down | locked));
            }
            (KEYBOARD, keyboard::KEY) => {
                let (serial, _, code, state) = (words.number()?, words.number()?, words.number()?, words.number()?);
                self.serial = serial;
                if state == DOWN {
                    self.repeating = (!STAY_DOWN.contains(&code)).then(|| (code, Instant::now() + REPEAT_AFTER));
                } else {
                    self.repeating = self.repeating.filter(|(held, _)| *held != code);
                }
                self.events.push_back(Event::Key(code, state == DOWN));
            }
            (DATA_DEVICE, data_device::DATA_OFFER) => self.offers.push((words.number()?, None)),
            (DATA_DEVICE, data_device::SELECTION) => {
                self.offer = Some(words.number()?).filter(|number| *number != 0);
                // Those before it are of no use any more.
                for (number, _) in self.offers.extract_if(.., |(number, _)| Some(*number) != self.offer) {
                    self.wire.say(number, data_offer::DESTROY, Arguments::new());
                }
            }
            (object, data_offer::OFFER) if self.offers.iter().any(|(number, _)| *number == object) => {
                let name = words.text()?;
                let kind = data_offer::TEXTS.iter().position(|text| *text == name);
                if let Some((_, best)) = self.offers.iter_mut().find(|(number, _)| *number == object) {
                    *best = [*best, kind].into_iter().flatten().min();
                }
            }
            (object, data_source::SEND) if self.copied.iter().any(|(number, _)| *number == object) => {
                let to = self.wire.file()?;
                if let Some((_, text)) = self.copied.iter().find(|(number, _)| *number == object) {
                    // (Whoever wants it may be slow to read it.)
                    let text = text.clone();
                    let _ = std::thread::Builder::new().spawn(move || sys::give(&mut File::from(to), text.as_bytes()));
                }
            }
            (object, data_source::CANCELLED) if self.copied.iter().any(|(number, _)| *number == object) => {
                self.copied.retain(|(number, _)| *number != object);
                self.wire.say(object, data_source::DESTROY, Arguments::new());
            }
            (object, buffer::RELEASE) => {
                if let Some((_, taken, _)) = self.memory.iter_mut().flat_map(|memory| &mut memory.buffers).find(|(number, ..)| *number == object) {
                    *taken = false;
                }
            }
            _ => {}
        }
        Some(Ok(()))
    }
}
