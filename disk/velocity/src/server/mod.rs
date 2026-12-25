//! The desktop: programs' windows on the screen, and the mouse and keyboard
//! for them. It speaks Wayland with them.
//!
//! - `requests`: what programs ask for
//! - `windows`: where windows are, and what the mouse and the keys do to them
//! - `popups`: programs' menus and hints, which belong to a window
//! - `panels`: what floats over them: `islands`, `dock` and `menu`
//! - `clipboard`: what was copied, for pasting
//! - `look`: how it looks
//!
//! What a program draws is copied when it says that it's done, so it can do
//! what it likes with its own memory after that, and can't harm this one.

mod clipboard;
mod dock;
mod islands;
mod keymap;
mod layers;
pub mod look;
mod menu;
mod panels;
mod popups;
mod requests;
mod windows;

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::picture::{Area, Picture};
use crate::programs::Program;
use crate::protocol::{DISPLAY, callback, display, surface};
use crate::settings::Settings;
use crate::style::Palette;
use crate::sys;
use crate::wire::{Arguments, Wire};
pub use crate::monitor::Status;
use clipboard::Copied;
use dock::Slide;
use islands::Power;
use menu::Menu;
pub use panels::Wish;
use panels::Seen;
use popups::Popup;
use requests::Client;
use windows::{Grab, Window};

/// Where the desktop is shown.
pub trait Output {
    /// Show this part of `picture`, which is as big as the screen.
    fn show(&mut self, picture: &Picture, area: Area);
}

/// What the mouse and keyboard say.
pub trait Input {
    /// What to wait for.
    fn descriptors(&self) -> Vec<RawFd>;
    /// Pass on what there is. False if it's all to end.
    fn events(&mut self, desktop: &mut Desktop) -> io::Result<bool>;
}

/// A program, by the number it got when it came.
type ClientId = usize;

/// The shortest time between two pictures.
const FRAME: Duration = Duration::from_millis(16);
/// The most separate places that are drawn again at a time.
const MOST_PLACES: usize = 8;

pub struct Desktop {
    width: i32,
    height: i32,
    clients: BTreeMap<ClientId, Client>,
    next_client: ClientId,
    /// From the one furthest behind to the one in front.
    windows: Vec<Window>,
    /// Each after the one that it belongs to.
    popups: Vec<Popup>,
    /// How many were opened, for where the next one goes.
    opened: usize,
    serial: u32,
    start: Instant,
    pointer: (i32, i32),
    /// Which mouse buttons and keys are down.
    buttons: Vec<u32>,
    keys: Vec<u32>,
    /// Caps Lock is on.
    capitals: bool,
    grab: Grab,
    /// Whose surface the pointer is over.
    over: Option<(ClientId, u32)>,
    /// Which window is in front, and who gets the keys: that, or a menu of it.
    focus: Option<(ClientId, u32)>,
    types: Option<(ClientId, u32)>,
    /// When and where the bar of a window was clicked last.
    clicked: Option<(Instant, i32, i32)>,
    background: Picture,
    shown: Picture,
    changed: Vec<Area>,
    /// How the pointer looks: the edges it could pull.
    shape: u32,
    /// The button on a window's bar that the pointer is on.
    lit: Option<((ClientId, u32), usize)>,
    menu: Option<Menu>,
    power: Option<Power>,
    slide: Slide,
    copied: Option<Rc<Copied>>,
    /// The islands, the dock and the rest as they were drawn last.
    seen: Seen,
    /// The Windows key went down, and nothing else since.
    tapped: bool,
    settings: Settings,
    palette: Palette,
    /// What the menu has.
    programs: Vec<Program>,
    /// What the islands say.
    pub status: Status,
    /// What somebody chose that isn't the desktop's to do.
    pub wishes: Vec<Wish>,
}

impl Desktop {
    pub fn new(width: usize, height: usize) -> Desktop {
        let background = look::background(width, height, 0);
        Desktop {
            width: width as i32,
            height: height as i32,
            clients: BTreeMap::new(),
            next_client: 1,
            windows: Vec::new(),
            popups: Vec::new(),
            opened: 0,
            serial: 0,
            start: Instant::now(),
            pointer: (width as i32 / 2, height as i32 / 2),
            buttons: Vec::new(),
            keys: Vec::new(),
            capitals: false,
            grab: Grab::None,
            over: None,
            focus: None,
            types: None,
            clicked: None,
            shown: background.clone(),
            changed: vec![background.whole()],
            background,
            shape: 0,
            lit: None,
            menu: None,
            power: None,
            slide: Slide::THERE,
            copied: None,
            seen: Seen::default(),
            tapped: false,
            settings: Settings::default(),
            palette: Palette::of(&Settings::default()),
            programs: Vec::new(),
            status: Status::default(),
            wishes: Vec::new(),
        }
    }

    /// Milliseconds, for programs to compare.
    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    fn whole(&self) -> Area {
        Area::new(0, 0, self.width, self.height)
    }

    /// `area` has to be drawn again.
    fn change(&mut self, area: Area) {
        let area = area.within(self.whole());
        if area.is_empty() {
            return;
        }
        // Together with those it touches: nothing is drawn twice.
        let mut all = area;
        while let Some(at) = self.changed.iter().position(|other| !other.within(all).is_empty()) {
            all = all.with(self.changed.swap_remove(at));
        }
        self.changed.push(all);
        if self.changed.len() > MOST_PLACES {
            all = self.changed.drain(..).fold(Area::NONE, Area::with);
            self.changed.push(all);
        }
    }

    /// Do as was chosen.
    pub fn set(&mut self, settings: Settings) {
        if settings.background != self.settings.background {
            self.background = look::background(self.width as usize, self.height as usize, settings.background);
        }
        if settings != self.settings {
            self.refresh();
        }
        (self.settings, self.palette) = (settings, Palette::of(&settings));
    }

    /// What there is to start. (Its icons are on windows too.)
    pub fn set_programs(&mut self, programs: Vec<Program>) {
        if programs != self.programs {
            self.programs = programs;
            self.refresh();
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Have everything drawn again.
    pub fn refresh(&mut self) {
        self.change(self.whole());
    }

    pub fn connect(&mut self, socket: UnixStream) -> io::Result<()> {
        let client = Client::new(Wire::new(socket)?);
        self.clients.insert(self.next_client, client);
        self.next_client += 1;
        Ok(())
    }

    fn say(&mut self, who: ClientId, object: u32, code: u16, arguments: Arguments) {
        if let Some(client) = self.clients.get_mut(&who) {
            client.wire.say(object, code, arguments);
        }
    }

    /// Hear what `who` has to say.
    fn hear(&mut self, who: ClientId) {
        let result = (|| -> Result<(), Gone> {
            let client = self.clients.get_mut(&who).ok_or("it's gone")?;
            let there = client.wire.receive()?;
            for message in client.wire.messages()? {
                self.request(who, &message)?;
            }
            if there { Ok(()) } else { Err(Gone) }
        })();
        // (What's wrong it has been told: see `request`.)
        if let Err(Gone) = result {
            self.forget(who);
        }
    }

    /// It has ended, or is to be shut out.
    fn forget(&mut self, who: ClientId) {
        self.remove_popups_of_client(who);
        while let Some(at) = self.windows.iter().position(|window| window.client == who) {
            self.remove_window(at);
        }
        if let Some(mut client) = self.clients.remove(&who) {
            let _ = client.wire.send();
        }
        self.source_gone(who, None);
        self.look_again();
    }

    /// Something is on its way to another place.
    pub fn is_moving(&self) -> bool {
        self.slide.is_moving()
    }

    /// Whether a picture is due: something changed, or a program waits to
    /// draw its next one.
    fn is_due(&self) -> bool {
        !self.changed.is_empty() || self.is_moving() || self.surfaces_shown().into_iter().any(|(who, surface)| {
            self.clients.get(&who).and_then(|client| client.surfaces.get(&surface)).is_some_and(|surface| !surface.callbacks.is_empty())
        })
    }

    fn surfaces_shown(&self) -> Vec<(ClientId, u32)> {
        let windows = self.windows.iter().filter(|window| window.is_visible()).map(|window| (window.client, window.surface));
        let mut shown: Vec<(ClientId, u32)> = windows.chain(self.popups_shown()).collect();
        // And what's in them.
        let inner: Vec<(ClientId, u32)> = shown.iter().flat_map(|&(who, surface)| {
            let inner = self.clients.get(&who).map(|client| client.shown_in(surface)).unwrap_or_default();
            inner.into_iter().map(move |surface| (who, surface))
        }).collect();
        shown.extend(inner);
        shown
    }

    /// Draw what changed, and tell the programs that it's time for more.
    pub fn draw(&mut self, output: &mut dyn Output) {
        self.look_at_panels();
        self.change_glass();
        let changed = std::mem::take(&mut self.changed);
        for &area in &changed {
            self.shown.copy(&self.background, area);
            let count = self.windows.len();
            for index in 0..count {
                self.draw_window(index, area);
                self.draw_popups(index, area);
            }
            self.draw_panels(area);
            look::draw_pointer(&mut self.shown, self.pointer.0, self.pointer.1, self.shape, area);
        }
        for area in changed {
            output.show(&self.shown, area);
        }
        let time = self.time();
        for (who, surface) in self.surfaces_shown() {
            let Some(client) = self.clients.get_mut(&who) else { continue };
            let Some(surface) = client.surfaces.get_mut(&surface) else { continue };
            for id in std::mem::take(&mut surface.callbacks) {
                client.wire.say(id, callback::DONE, Arguments::new().number(time));
                client.wire.say(DISPLAY, display::DELETE_ID, Arguments::new().number(id));
            }
        }
    }

    fn send_all(&mut self) {
        let gone: Vec<ClientId> = self.clients.iter_mut().filter_map(|(&who, client)| client.wire.send().is_err().then_some(who)).collect();
        gone.into_iter().for_each(|who| self.forget(who));
    }

    /// Run until `input` says it's over, or `each` with a false, which is asked every time
    /// something happened.
    pub fn run(&mut self, listener: &UnixListener, input: &mut dyn Input, output: &mut dyn Output, mut each: impl FnMut(&mut Desktop) -> io::Result<bool>) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        let mut last = Instant::now() - FRAME;
        loop {
            self.send_all();
            self.look_at_panels();
            let mut files = vec![(listener.as_raw_fd(), false)];
            files.extend(input.descriptors().into_iter().map(|file| (file, false)));
            let inputs = files.len();
            let clients: Vec<ClientId> = self.clients.keys().copied().collect();
            files.extend(self.clients.values().map(|client| (client.wire.descriptor(), client.wire.is_full())));
            let due = self.is_due().then(|| FRAME.saturating_sub(last.elapsed()));
            // (Now and then in any case, for who doesn't answer.)
            let patience = due.map_or(1000, |time| time.as_millis() as u32);
            let ready = sys::wait(&files, Some(patience))?;
            if ready[0] {
                match listener.accept() {
                    Ok((socket, _)) => self.connect(socket)?,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
            }
            if ready[1..inputs].contains(&true) && !input.events(self)? {
                return Ok(());
            }
            for (who, _) in clients.into_iter().zip(&ready[inputs..]).filter(|(_, ready)| **ready) {
                self.hear(who);
            }
            if !each(self)? {
                return Ok(());
            }
            self.look_at_panels();
            if self.is_due() && last.elapsed() >= FRAME {
                last = Instant::now();
                self.draw(output);
            }
        }
    }
}

/// A program whose connection is over. (What was wrong it was told.)
struct Gone;

impl From<&str> for Gone {
    fn from(_: &str) -> Gone {
        Gone
    }
}

impl From<io::Error> for Gone {
    fn from(_: io::Error) -> Gone {
        Gone
    }
}

/// `wl_surface.enter`: a window is on this screen.
const ON_SCREEN: u16 = surface::ENTER;
