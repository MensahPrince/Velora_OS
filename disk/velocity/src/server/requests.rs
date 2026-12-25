//! What programs ask for, in Wayland.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::rc::Rc;

use super::clipboard::Copied;
use super::popups::Rules;
use super::windows::{Mode, Window};
use super::{ClientId, Desktop, Gone};
use crate::picture::{Area, Picture};
use crate::protocol::*;
use crate::wire::{Arguments, Message, Reader, Wire};

/// The most that one program may have.
const MOST_OBJECTS: usize = 10_000;
const LARGEST_SIDE: i32 = 8192;

pub struct Client {
    pub wire: Wire,
    /// What it has, by the numbers that it gave them, and in which version of
    /// the protocol.
    objects: HashMap<u32, (Object, u32)>,
    /// The number for the next one that the desktop gives it.
    next_own: u32,
    pub surfaces: HashMap<u32, Surface>,
}

#[derive(Clone)]
pub(super) enum Object {
    Display,
    Registry,
    Compositor,
    /// What was added to it and taken away, in turn.
    Region(Rc<RefCell<Vec<(bool, Area)>>>),
    Memory,
    Pool(Rc<Pool>),
    Buffer(Rc<Buffer>),
    Surface,
    Seat,
    Pointer,
    Keyboard,
    /// (There's none, and it never says a thing.)
    Touch,
    Output,
    WindowBase,
    Positioner(Rc<Cell<Rules>>),
    /// The surface each of these is about.
    XdgSurface(u32),
    Toplevel(u32),
    Popup(u32),
    FrameManager,
    Frame(u32),
    DataManager,
    DataDevice,
    /// Something to paste, and the kinds that it can be had as.
    DataSource(Rc<RefCell<Vec<String>>>),
    DataOffer(Rc<Copied>),
}

/// Memory that a program shares.
pub(super) struct Pool {
    file: File,
    size: Cell<i32>,
}

/// A picture in it.
pub(super) struct Buffer {
    pool: Rc<Pool>,
    start: i32,
    width: i32,
    height: i32,
    /// Bytes from one line to the next.
    pitch: i32,
    clear: bool,
}

#[derive(Default)]
pub struct Surface {
    /// What it's to show from the next `commit` on: Some(None) is nothing.
    next: Option<Option<(u32, Rc<Buffer>)>>,
    next_changed: Area,
    next_callbacks: Vec<u32>,
    next_part: Option<Area>,
    next_input: Option<Option<Vec<(bool, Area)>>>,
    /// Where it wants the mouse, if it said so (as `Region`).
    input: Option<Vec<(bool, Area)>>,
    /// Who wants to know when it's been shown.
    pub callbacks: Vec<u32>,
    pub content: Option<Content>,
    /// Its `xdg_surface`, and whether it's a pointer's picture.
    xdg: Option<u32>,
    cursor: bool,
}

impl Surface {
    /// Whether it wants the mouse at this place. None if it didn't say.
    pub fn takes_mouse(&self, x: i32, y: i32) -> Option<bool> {
        let input = self.input.as_ref()?;
        Some(input.iter().rev().find(|(_, area)| area.has(x, y)).is_some_and(|(added, _)| *added))
    }
}

pub struct Content {
    pub picture: Picture,
    /// One can see through it.
    pub clear: bool,
}

/// A mistake, which ends the connection: about which object, and Wayland's
/// number for it.
pub(super) struct Fault(u32, u32, String);

pub(super) fn fault<T>(object: u32, code: u32, text: &str) -> Result<T, Fault> {
    Err(Fault(object, code, text.to_string()))
}

/// What's there to be used, and in which version.
const GLOBALS: [(&str, u32); 7] = [
    (compositor::NAME, compositor::VERSION),
    (shm::NAME, 1),
    (seat::NAME, seat::VERSION),
    (output::NAME, output::VERSION),
    (wm_base::NAME, wm_base::VERSION),
    (decoration_manager::NAME, 1),
    (data_device_manager::NAME, data_device_manager::VERSION),
];

/// Numbers from here on are the desktop's to give.
const OWN: u32 = 0xFF00_0000;

impl Client {
    pub fn new(wire: Wire) -> Client {
        Client { wire, next_own: OWN, objects: HashMap::from([(DISPLAY, (Object::Display, 1))]), surfaces: HashMap::new() }
    }

    pub fn version(&self, id: u32) -> u32 {
        self.objects.get(&id).map_or(0, |(_, version)| *version)
    }

    pub(super) fn object(&self, id: u32) -> Option<&Object> {
        self.objects.get(&id).map(|(object, _)| object)
    }

    pub(super) fn all(&self, which: impl Fn(&Object) -> bool) -> Vec<u32> {
        let mut ids: Vec<u32> = self.objects.iter().filter(|(_, (object, _))| which(object)).map(|(id, _)| *id).collect();
        ids.sort_unstable();
        ids
    }

    /// Those of positioner `id`.
    pub(super) fn rules(&self, id: u32) -> Option<Rules> {
        match self.object(id) {
            Some(Object::Positioner(rules)) => Some(rules.get()),
            _ => None,
        }
    }

    pub fn outputs(&self) -> Vec<u32> {
        self.all(|object| matches!(object, Object::Output))
    }

    pub fn base(&self) -> Option<u32> {
        self.all(|object| matches!(object, Object::WindowBase)).first().copied()
    }

    pub(super) fn add(&mut self, id: u32, object: Object, version: u32) -> Result<(), Fault> {
        if id == 0 || id >= OWN || self.objects.contains_key(&id) {
            return fault(DISPLAY, display::INVALID_OBJECT, "a number that can't be given to something new");
        }
        if self.objects.len() >= MOST_OBJECTS {
            return fault(DISPLAY, display::NO_MEMORY, "too many objects");
        }
        self.objects.insert(id, (object, version));
        Ok(())
    }

    /// Give it something with a number of the desktop's, of the version that
    /// `like` has. None if it has too much already.
    pub(super) fn add_own(&mut self, object: Object, like: u32) -> Option<u32> {
        if self.objects.len() >= MOST_OBJECTS || self.next_own == u32::MAX {
            return None;
        }
        // (One after the other, as libwayland wants them.)
        let id = self.next_own;
        self.next_own += 1;
        self.objects.insert(id, (object, self.version(like)));
        Some(id)
    }

    pub(super) fn remove(&mut self, id: u32) {
        self.objects.remove(&id);
        if id < OWN {
            self.wire.say(DISPLAY, display::DELETE_ID, Arguments::new().number(id));
        }
    }
}

impl Desktop {
    pub(super) fn pointers(&self, who: ClientId) -> Vec<u32> {
        self.clients.get(&who).map(|client| client.all(|object| matches!(object, Object::Pointer))).unwrap_or_default()
    }

    pub(super) fn keyboards(&self, who: ClientId) -> Vec<u32> {
        self.clients.get(&who).map(|client| client.all(|object| matches!(object, Object::Keyboard))).unwrap_or_default()
    }

    /// Do what a message asks for. If it's a mistake, the program is told, and
    /// that's the end of it.
    pub(super) fn request(&mut self, who: ClientId, message: &Message) -> Result<(), Gone> {
        self.handle(who, message).map_err(|Fault(object, code, text)| {
            self.say(who, DISPLAY, display::ERROR, Arguments::new().number(object).number(code).text(&text));
            Gone
        })
    }

    fn handle(&mut self, who: ClientId, message: &Message) -> Result<(), Fault> {
        let id = message.object;
        let Some(client) = self.clients.get_mut(&who) else { return Ok(()) };
        let Some((object, version)) = client.objects.get(&id).cloned() else {
            return fault(DISPLAY, display::INVALID_OBJECT, &format!("there's no object {id}"));
        };
        let mut arguments = Reader(&message.body);
        let known = match object {
            Object::Display => self.on_display(who, message.code, &mut arguments),
            Object::Registry => self.on_registry(who, message.code, &mut arguments),
            Object::Compositor => (|| {
                let new = arguments.number()?;
                Some(match message.code {
                    compositor::CREATE_SURFACE => client.add(new, Object::Surface, version).map(|()| drop(client.surfaces.insert(new, Surface::default()))),
                    compositor::CREATE_REGION => client.add(new, Object::Region(Rc::default()), version),
                    _ => return None,
                })
            })(),
            Object::Region(areas) => (|| {
                match message.code {
                    region::DESTROY => client.remove(id),
                    region::ADD | region::SUBTRACT => {
                        let (x, y, width, height) = (arguments.signed()?, arguments.signed()?, arguments.signed()?, arguments.signed()?);
                        let mut areas = areas.borrow_mut();
                        if areas.len() >= MOST_OBJECTS {
                            return Some(fault(DISPLAY, display::NO_MEMORY, "too much in a region"));
                        }
                        areas.push((message.code == region::ADD, Area { left: x, top: y, right: x.saturating_add(width), bottom: y.saturating_add(height) }));
                    }
                    _ => return None,
                }
                Some(Ok(()))
            })(),
            Object::Memory => on_memory(client, id, message.code, &mut arguments),
            Object::Pool(pool) => on_pool(client, id, &pool, message.code, &mut arguments),
            Object::Buffer(_) => (message.code == buffer::DESTROY).then(|| Ok(client.remove(id))),
            Object::Surface => self.on_surface(who, id, message.code, &mut arguments),
            Object::Seat => self.on_seat(who, id, version, message.code, &mut arguments),
            Object::Pointer => (|| {
                match message.code {
                    // It's always the desktop's own, but the surface has to
                    // be one that can be used for this.
                    pointer::SET_CURSOR => {
                        let (_, surface) = (arguments.number()?, arguments.number()?);
                        if let Some(surface) = client.surfaces.get_mut(&surface) {
                            if surface.xdg.is_some() {
                                return Some(fault(id, 0, "that surface is a window"));
                            }
                            surface.cursor = true;
                        }
                    }
                    pointer::RELEASE => client.remove(id),
                    _ => return None,
                }
                Some(Ok(()))
            })(),
            // (Each has only its release.)
            Object::Keyboard | Object::Touch | Object::Output => (message.code == 0).then(|| Ok(client.remove(id))),
            Object::WindowBase => self.on_base(who, id, version, message.code, &mut arguments),
            Object::Positioner(_) if message.code == positioner::DESTROY => Some(Ok(client.remove(id))),
            Object::Positioner(rules) => {
                let mut new = rules.get();
                let result = new.set(id, message.code, &mut arguments);
                rules.set(new);
                result
            }
            Object::Popup(surface) => self.on_popup(who, id, surface, message.code, &mut arguments),
            Object::XdgSurface(surface) => self.on_xdg_surface(who, id, surface, version, message.code, &mut arguments),
            Object::Toplevel(surface) => self.on_toplevel(who, id, surface, message.code, &mut arguments),
            Object::FrameManager => self.on_frame_manager(who, id, version, message.code, &mut arguments),
            Object::Frame(surface) => self.on_frame(who, id, surface, message.code),
            Object::DataManager => self.on_data_manager(who, version, message.code, &mut arguments),
            Object::DataDevice => self.on_data_device(who, id, message.code, &mut arguments),
            Object::DataSource(kinds) => self.on_data_source(who, id, &kinds, message.code, &mut arguments),
            Object::DataOffer(copied) => self.on_data_offer(who, id, &copied, message.code, &mut arguments),
        };
        known.unwrap_or_else(|| fault(id, display::INVALID_METHOD, &format!("request {} isn't known, or not as it should be", message.code)))
    }

    // Each of these gives None for a request that isn't there, or whose
    // arguments aren't.

    fn on_display(&mut self, who: ClientId, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let new = arguments.number()?;
        let serial = self.next_serial();
        let client = self.clients.get_mut(&who)?;
        Some(match code {
            display::SYNC => {
                client.wire.say(new, callback::DONE, Arguments::new().number(serial));
                client.wire.say(DISPLAY, display::DELETE_ID, Arguments::new().number(new));
                Ok(())
            }
            display::GET_REGISTRY => client.add(new, Object::Registry, 1).map(|()| {
                for (index, (name, version)) in GLOBALS.iter().enumerate() {
                    client.wire.say(new, registry::GLOBAL, Arguments::new().number(index as u32 + 1).text(name).number(*version));
                }
            }),
            _ => return None,
        })
    }

    fn on_registry(&mut self, who: ClientId, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        if code != registry::BIND {
            return None;
        }
        let (number, name, version, new) = (arguments.number()?, arguments.text()?, arguments.number()?, arguments.number()?);
        let found = GLOBALS.get((number as usize).wrapping_sub(1)).filter(|(global, newest)| *global == name && (1..=*newest).contains(&version));
        let Some((name, _)) = found else {
            return Some(fault(DISPLAY, display::INVALID_OBJECT, &format!("there's no {name} {version} here")));
        };
        let object = match *name {
            compositor::NAME => Object::Compositor,
            shm::NAME => Object::Memory,
            seat::NAME => Object::Seat,
            output::NAME => Object::Output,
            wm_base::NAME => Object::WindowBase,
            data_device_manager::NAME => Object::DataManager,
            _ => Object::FrameManager,
        };
        let (width, height) = (self.width, self.height);
        let client = self.clients.get_mut(&who)?;
        if let Err(fault) = client.add(new, object, version) {
            return Some(Err(fault));
        }
        let mut say = |code: u16, arguments: Arguments| client.wire.say(new, code, arguments);
        match *name {
            shm::NAME => [shm::ARGB, shm::XRGB].into_iter().for_each(|format| say(shm::FORMAT, Arguments::new().number(format))),
            seat::NAME => {
                say(seat::CAPABILITIES, Arguments::new().number(seat::HAS));
                if version >= 2 {
                    say(seat::CALLED, Arguments::new().text("seat0"));
                }
            }
            output::NAME => {
                // In millimetres, for the usual 96 dots to an inch.
                let real = |size: i32| size * 254 / 960;
                const CURRENT_AND_BEST: u32 = 3;
                say(output::GEOMETRY, Arguments::new().signed(0).signed(0).signed(real(width)).signed(real(height)).signed(0).text("Velora").text("screen").signed(0));
                say(output::MODE, Arguments::new().number(CURRENT_AND_BEST).signed(width).signed(height).signed(60_000));
                if version >= 2 {
                    say(output::SCALE, Arguments::new().signed(1));
                    say(output::DONE, Arguments::new());
                }
            }
            _ => {}
        }
        Some(Ok(()))
    }

    fn on_seat(&mut self, who: ClientId, id: u32, version: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let client = self.clients.get_mut(&who)?;
        if code == seat::RELEASE {
            client.remove(id);
            return Some(Ok(()));
        }
        let new = arguments.number()?;
        let object = match code {
            seat::GET_POINTER => Object::Pointer,
            seat::GET_KEYBOARD => Object::Keyboard,
            seat::GET_TOUCH => Object::Touch,
            _ => return None,
        };
        if let Err(fault) = client.add(new, object, version) {
            return Some(Err(fault));
        }
        match code {
            seat::GET_POINTER => self.enter(who, new),
            seat::GET_KEYBOARD => {
                // No table of what the keys mean yet, only their numbers.
                const NONE: u32 = 0;
                if let Ok(nothing) = File::open("/dev/null") {
                    self.say(who, new, keyboard::KEYMAP, Arguments::new().number(NONE).file(nothing.into()).number(0));
                }
                if version >= 4 {
                    // So often a second, after so many milliseconds.
                    self.say(who, new, keyboard::REPEAT_INFO, Arguments::new().signed(25).signed(500));
                }
                self.give_keys(who, new);
            }
            _ => {}
        }
        Some(Ok(()))
    }

    fn on_surface(&mut self, who: ClientId, id: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        if code == surface::DESTROY {
            if let Some(index) = self.index_of((who, id)) {
                self.remove_window(index);
            }
            self.remove_popup((who, id));
            let client = self.clients.get_mut(&who)?;
            client.surfaces.remove(&id);
            client.remove(id);
            return Some(Ok(()));
        }
        if code == surface::COMMIT {
            return Some(self.commit(who, id));
        }
        let client = self.clients.get_mut(&who)?;
        let surface = client.surfaces.get_mut(&id)?;
        match code {
            surface::ATTACH => {
                let buffer = arguments.number()?;
                surface.next = Some(match client.objects.get(&buffer) {
                    Some((Object::Buffer(about), _)) => Some((buffer, about.clone())),
                    _ if buffer == 0 => None,
                    _ => return Some(fault(DISPLAY, display::INVALID_OBJECT, "that's no buffer")),
                });
            }
            // (One counts in the surface's pixels, one in the buffer's: the
            // same, as nothing is scaled here.)
            surface::DAMAGE | surface::DAMAGE_BUFFER => {
                let (x, y) = (arguments.signed()?, arguments.signed()?);
                let (width, height) = (arguments.signed()?, arguments.signed()?);
                let area = Area { left: x, top: y, right: x.saturating_add(width), bottom: y.saturating_add(height) };
                surface.next_changed = surface.next_changed.with(area);
            }
            surface::FRAME => {
                let new = arguments.number()?;
                // (Its number is taken until it's been called.)
                if new == 0 || client.objects.contains_key(&new) || surface.next_callbacks.len() > 1000 {
                    return Some(fault(DISPLAY, display::INVALID_OBJECT, "a number that can't be given to something new"));
                }
                surface.next_callbacks.push(new);
            }
            surface::SET_INPUT_REGION => {
                let region = arguments.number()?;
                surface.next_input = Some(match client.objects.get(&region) {
                    Some((Object::Region(areas), _)) => Some(areas.borrow().clone()),
                    _ if region == 0 => None,
                    _ => return Some(fault(DISPLAY, display::INVALID_OBJECT, "that's no region")),
                });
            }
            surface::SET_OPAQUE_REGION | surface::SET_BUFFER_TRANSFORM => {}
            surface::SET_BUFFER_SCALE => {
                if arguments.signed()? != 1 {
                    return Some(fault(id, surface::INVALID_SCALE, "this screen has a scale of 1"));
                }
            }
            _ => return None,
        }
        Some(Ok(()))
    }

    /// From now on, everything about the surface is as it was said since the
    /// last time.
    fn commit(&mut self, who: ClientId, id: u32) -> Result<(), Fault> {
        let index = self.index_of((who, id));
        let popup = self.popup_of((who, id));
        let Some(client) = self.clients.get_mut(&who) else { return Ok(()) };
        let Some(surface) = client.surfaces.get_mut(&id) else { return Ok(()) };
        if let Some(input) = surface.next_input.take() {
            surface.input = input;
        }
        surface.callbacks.append(&mut surface.next_callbacks);
        let changed = std::mem::replace(&mut surface.next_changed, Area::NONE);
        let next = surface.next.take();
        let part = surface.next_part.take();
        if let (Some(xdg), Some(Some(_))) = (surface.xdg, &next) {
            match index {
                None if popup.is_none() => return fault(xdg, xdg_surface::NOT_CONSTRUCTED, "it isn't a window yet"),
                None if popup.is_some_and(|popup| !self.popups[popup].is_ready()) => {
                    return fault(xdg, xdg_surface::UNCONFIGURED_BUFFER, "it has to acknowledge a configuration first");
                }
                Some(index) if !self.windows[index].configured || !self.windows[index].open && self.windows[index].taken.is_none() => {
                    return fault(xdg, xdg_surface::UNCONFIGURED_BUFFER, "it has to acknowledge a configuration first");
                }
                _ => {}
            }
        }
        let mut drawn = Area::NONE;
        match next {
            Some(Some((number, buffer))) => {
                let result = take_picture(&mut surface.content, &buffer, changed);
                // It has been copied: the program can have it back.
                if client.objects.contains_key(&number) {
                    client.wire.say(number, buffer::RELEASE, Arguments::new());
                }
                match result {
                    Ok(area) => drawn = area,
                    Err(why) => return fault(DISPLAY, display::NO_MEMORY, &why),
                }
            }
            Some(None) => surface.content = None,
            None => {}
        }
        if surface.cursor || index.is_none() && popup.is_none_or(|popup| self.popups[popup].done) {
            // It's never shown, so nothing is to be waited for.
            let time = self.time();
            let Some(client) = self.clients.get_mut(&who) else { return Ok(()) };
            for id in client.surfaces.get_mut(&id).map(|surface| std::mem::take(&mut surface.callbacks)).unwrap_or_default() {
                client.wire.say(id, callback::DONE, Arguments::new().number(time));
                client.wire.say(DISPLAY, display::DELETE_ID, Arguments::new().number(id));
            }
        }
        let size = surface_size(self.clients.get(&who), id);
        if let Some(popup) = popup {
            self.popup_committed(popup, size, part, drawn);
        }
        let Some(index) = index else { return Ok(()) };
        if part.is_some() {
            self.windows[index].part = part;
        }
        let Some((width, height)) = size else {
            if self.windows[index].open {
                self.close_window(index);
            } else if !self.windows[index].configured {
                // It's ready to be told how large it should be.
                self.windows[index].configured = true;
                let (width, height) = self.windows[index].size_asked;
                self.configure(index, width, height);
            }
            return Ok(());
        };
        let whole = Area::new(0, 0, width, height);
        let part = self.windows[index].part.map(|part| part.within(whole)).filter(|part| !part.is_empty()).unwrap_or(whole);
        self.drawn(index, part.width(), part.height(), (part.left, part.top));
        if !self.windows[index].open {
            self.open_window(index);
        }
        let window = &self.windows[index.min(self.windows.len() - 1)];
        if (window.client, window.surface) == (who, id) && window.is_visible() {
            let area = drawn.moved(window.x - part.left, window.y + window.bar() - part.top).within(window.outer());
            self.change(area);
        }
        Ok(())
    }

    fn on_base(&mut self, who: ClientId, id: u32, version: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let client = self.clients.get_mut(&who)?;
        Some(match code {
            wm_base::DESTROY => {
                if client.objects.values().any(|(object, _)| matches!(object, Object::XdgSurface(_))) {
                    return Some(fault(id, wm_base::DEFUNCT_SURFACES, "there are still windows"));
                }
                client.remove(id);
                Ok(())
            }
            wm_base::CREATE_POSITIONER => client.add(arguments.number()?, Object::Positioner(Rc::default()), version),
            wm_base::GET_XDG_SURFACE => {
                let (new, number) = (arguments.number()?, arguments.number()?);
                let Some(surface) = client.surfaces.get_mut(&number) else {
                    return Some(fault(DISPLAY, display::INVALID_OBJECT, "that's no surface"));
                };
                if surface.xdg.is_some() || surface.cursor {
                    return Some(fault(id, wm_base::ROLE, "that surface is something already"));
                }
                if surface.content.is_some() || matches!(surface.next, Some(Some(_))) {
                    return Some(fault(id, wm_base::INVALID_SURFACE_STATE, "that surface has a picture already"));
                }
                surface.xdg = Some(new);
                client.add(new, Object::XdgSurface(number), version)
            }
            wm_base::PONG => {
                let serial = arguments.number()?;
                for window in self.windows.iter_mut().filter(|window| window.client == who) {
                    window.silent = window.silent.filter(|(asked, _)| *asked != serial);
                }
                Ok(())
            }
            _ => return None,
        })
    }

    fn on_xdg_surface(&mut self, who: ClientId, id: u32, number: u32, version: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let index = self.index_of((who, number));
        let popup = self.popup_of((who, number));
        let client = self.clients.get_mut(&who)?;
        match code {
            xdg_surface::DESTROY => {
                if let Some(index) = index {
                    self.remove_window(index);
                }
                self.remove_popup((who, number));
                let client = self.clients.get_mut(&who)?;
                if let Some(surface) = client.surfaces.get_mut(&number) {
                    (surface.xdg, surface.content) = (None, None);
                }
                client.remove(id);
            }
            xdg_surface::GET_TOPLEVEL => {
                if index.or(popup).is_some() {
                    return Some(fault(id, xdg_surface::ALREADY_CONSTRUCTED, "it's a window already"));
                }
                let new = arguments.number()?;
                if let Err(fault) = client.add(new, Object::Toplevel(number), version) {
                    return Some(Err(fault));
                }
                // Not in front of the others before there's something to see.
                self.windows.insert(0, Window {
                    client: who,
                    surface: number,
                    xdg_surface: id,
                    toplevel: new,
                    framed: false,
                    title: String::new(),
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    from: (0, 0),
                    part: None,
                    app: String::new(),
                    number: 0,
                    mode: Mode::Normal,
                    wanted: Mode::Normal,
                    before: None,
                    least: (0, 0),
                    most: (0, 0),
                    open: false,
                    away: false,
                    asked: Vec::new(),
                    taken: None,
                    configured: false,
                    size_asked: (0, 0),
                    waiting: false,
                    anchor: None,
                    silent: None,
                });
            }
            xdg_surface::GET_POPUP => {
                let (new, parent, rules) = (arguments.number()?, arguments.number()?, arguments.number()?);
                if index.or(popup).is_some() {
                    return Some(fault(id, xdg_surface::ALREADY_CONSTRUCTED, "it's a window already"));
                }
                let parent = match client.object(parent) {
                    Some(Object::XdgSurface(surface)) => Some(*surface),
                    _ => None,
                };
                let Some(rules) = client.rules(rules) else {
                    return Some(fault(DISPLAY, display::INVALID_OBJECT, "that's no positioner"));
                };
                let base = client.base().unwrap_or(id);
                let added = client.add(new, Object::Popup(number), version);
                return Some(added.and_then(|()| self.add_popup(who, base, [number, id, new], parent, rules)));
            }
            xdg_surface::SET_WINDOW_GEOMETRY => {
                let (x, y, width, height) = (arguments.signed()?, arguments.signed()?, arguments.signed()?, arguments.signed()?);
                if width <= 0 || height <= 0 {
                    return Some(fault(id, xdg_surface::INVALID_SIZE, "a window has to have a size"));
                }
                if let Some(surface) = client.surfaces.get_mut(&number) {
                    surface.next_part = Some(Area { left: x, top: y, right: x.saturating_add(width), bottom: y.saturating_add(height) });
                }
            }
            xdg_surface::ACK_CONFIGURE => {
                let serial = arguments.number()?;
                if let Some(popup) = popup {
                    if !self.popup_acknowledges(popup, serial) {
                        return Some(fault(id, xdg_surface::INVALID_SERIAL, "there was no such configuration"));
                    }
                    return Some(Ok(()));
                }
                let Some(window) = index.map(|index| &mut self.windows[index]) else {
                    return Some(fault(id, xdg_surface::NOT_CONSTRUCTED, "it isn't a window yet"));
                };
                let Some(at) = window.asked.iter().position(|(asked, _)| *asked == serial) else {
                    return Some(fault(id, xdg_surface::INVALID_SERIAL, "there was no such configuration"));
                };
                window.taken = window.asked.drain(..=at).last().map(|(_, mode)| mode);
            }
            _ => return None,
        }
        Some(Ok(()))
    }

    fn on_toplevel(&mut self, who: ClientId, id: u32, number: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let index = self.index_of((who, number));
        if code == toplevel::DESTROY {
            if let Some(index) = index {
                self.remove_window(index);
            }
            let client = self.clients.get_mut(&who)?;
            if let Some(surface) = client.surfaces.get_mut(&number) {
                surface.content = None;
            }
            client.remove(id);
            return Some(Ok(()));
        }
        // (Its surface may be gone before it.)
        let Some(index) = index else { return Some(Ok(())) };
        match code {
            toplevel::SET_TITLE => {
                let title: String = arguments.text()?.chars().filter(|character| !character.is_control()).take(200).collect();
                self.windows[index].title = title;
                if self.windows[index].is_visible() {
                    self.change(self.windows[index].outer());
                }
            }
            toplevel::SET_APP_ID => {
                self.windows[index].app = arguments.text()?.chars().filter(|character| !character.is_control()).take(200).collect();
            }
            toplevel::SET_PARENT | toplevel::SHOW_WINDOW_MENU => {}
            toplevel::MOVE => self.hand_over(index, 0),
            toplevel::RESIZE => {
                let (_, _, edges) = (arguments.number()?, arguments.number()?, arguments.number()?);
                if edges > 10 || edges & 3 == 3 {
                    return Some(fault(id, toplevel::INVALID_RESIZE_EDGE, "no such edge"));
                }
                if edges != 0 {
                    self.hand_over(index, edges);
                }
            }
            toplevel::SET_MIN_SIZE | toplevel::SET_MAX_SIZE => {
                let size = (arguments.signed()?, arguments.signed()?);
                if size.0 < 0 || size.1 < 0 {
                    return Some(fault(id, toplevel::BAD_SIZE, "a size less than nothing"));
                }
                let window = &mut self.windows[index];
                if code == toplevel::SET_MIN_SIZE { window.least = size } else { window.most = size }
            }
            toplevel::SET_MAXIMIZED => self.set_mode(index, Mode::Maximized),
            toplevel::SET_FULLSCREEN => self.set_mode(index, Mode::Fullscreen),
            toplevel::UNSET_MAXIMIZED | toplevel::UNSET_FULLSCREEN => self.set_mode(index, Mode::Normal),
            toplevel::SET_MINIMIZED => self.put_away_from(index),
            _ => return None,
        }
        Some(Ok(()))
    }

    fn on_frame_manager(&mut self, who: ClientId, id: u32, version: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let client = self.clients.get_mut(&who)?;
        match code {
            decoration_manager::DESTROY => client.remove(id),
            decoration_manager::GET_TOPLEVEL_DECORATION => {
                let (new, top) = (arguments.number()?, arguments.number()?);
                let Some((Object::Toplevel(surface), _)) = client.objects.get(&top).cloned() else {
                    return Some(fault(DISPLAY, display::INVALID_OBJECT, "that's no window"));
                };
                if let Err(fault) = client.add(new, Object::Frame(surface), version) {
                    return Some(Err(fault));
                }
                client.wire.say(new, decoration::CONFIGURE, Arguments::new().number(decoration::SERVER_SIDE));
                if let Some(index) = self.index_of((who, surface)) {
                    if std::mem::replace(&mut self.windows[index].framed, true) {
                        return Some(fault(new, decoration::ALREADY_CONSTRUCTED, "it has a frame already"));
                    }
                    let (width, height) = self.windows[index].size_asked;
                    self.configure(index, width, height);
                }
            }
            _ => return None,
        }
        Some(Ok(()))
    }

    fn on_frame(&mut self, who: ClientId, id: u32, surface: u32, code: u16) -> Option<Result<(), Fault>> {
        let index = self.index_of((who, surface));
        match code {
            decoration::DESTROY => {
                self.clients.get_mut(&who)?.remove(id);
                if let Some(index) = index {
                    self.windows[index].framed = false;
                    self.change(self.whole());
                }
            }
            // Whatever it would like, it's the desktop's.
            decoration::SET_MODE | decoration::UNSET_MODE => {
                self.say(who, id, decoration::CONFIGURE, Arguments::new().number(decoration::SERVER_SIDE));
                if let Some(index) = index {
                    let (width, height) = self.windows[index].size_asked;
                    self.configure(index, width, height);
                }
            }
            _ => return None,
        }
        Some(Ok(()))
    }
}

fn surface_size(client: Option<&Client>, id: u32) -> Option<(i32, i32)> {
    let picture = &client?.surfaces.get(&id)?.content.as_ref()?.picture;
    Some((picture.width as i32, picture.height as i32))
}

fn on_memory(client: &mut Client, id: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
    if code != shm::CREATE_POOL {
        return None;
    }
    let (new, size) = (arguments.number()?, arguments.signed()?);
    let Some(file) = client.wire.file() else {
        return Some(fault(id, shm::INVALID_FD, "no file came with it"));
    };
    if size <= 0 {
        return Some(fault(id, shm::INVALID_STRIDE, "memory without a size"));
    }
    Some(client.add(new, Object::Pool(Rc::new(Pool { file: file.into(), size: Cell::new(size) })), 1))
}

fn on_pool(client: &mut Client, id: u32, pool: &Rc<Pool>, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
    match code {
        pool::CREATE_BUFFER => {
            let (new, start) = (arguments.number()?, arguments.signed()?);
            let (width, height, pitch) = (arguments.signed()?, arguments.signed()?, arguments.signed()?);
            let format = arguments.number()?;
            if format > shm::XRGB {
                return Some(fault(id, shm::INVALID_FORMAT, "a format that wasn't offered"));
            }
            let end = start as i64 + pitch as i64 * height as i64;
            if start < 0 || width <= 0 || height <= 0 || width.max(height) > LARGEST_SIDE || (pitch as i64) < width as i64 * 4 || end > pool.size.get() as i64 {
                return Some(fault(id, shm::INVALID_STRIDE, "a picture that doesn't fit in there"));
            }
            let buffer = Buffer { pool: pool.clone(), start, width, height, pitch, clear: format == shm::ARGB };
            return Some(client.add(new, Object::Buffer(Rc::new(buffer)), 1));
        }
        pool::DESTROY => client.remove(id),
        pool::RESIZE => {
            let size = arguments.signed()?;
            if size < pool.size.get() {
                return Some(fault(id, shm::INVALID_FD, "it can only grow"));
            }
            pool.size.set(size);
        }
        _ => return None,
    }
    Some(Ok(()))
}

/// Copy what changed of a program's picture. Where that is. It's read like
/// any file: were its memory mapped here, a program could take that away and
/// crash the desktop.
fn take_picture(content: &mut Option<Content>, buffer: &Buffer, changed: Area) -> Result<Area, String> {
    let (width, height) = (buffer.width as usize, buffer.height as usize);
    let whole = Area::new(0, 0, buffer.width, buffer.height);
    let same = content.as_ref().is_some_and(|old| (old.picture.width, old.picture.height, old.clear) == (width, height, buffer.clear));
    let area = if same { changed.within(whole) } else { whole };
    if !same {
        *content = Some(Content { picture: Picture::new(width, height), clear: buffer.clear });
    }
    let Some(content) = content else { return Ok(area) };
    let pitch = buffer.pitch as usize;
    // A good part at a time.
    let rows_at_once = (256 << 10) / pitch + 1;
    let mut bytes = Vec::new();
    let mut top = area.top as usize;
    while top < area.bottom as usize {
        let rows = rows_at_once.min(area.bottom as usize - top);
        let first = area.left as usize * 4;
        let length = (rows - 1) * pitch + area.width() as usize * 4;
        bytes.resize(length, 0);
        let start = buffer.start as u64 + (top * pitch + first) as u64;
        buffer.pool.file.read_exact_at(&mut bytes, start).map_err(|error| format!("its memory can't be read: {error}"))?;
        for row in 0..rows {
            let line = &mut content.picture.line_mut(top + row)[area.left as usize..area.right as usize];
            for (to, from) in line.iter_mut().zip(bytes[row * pitch..].chunks_exact(4)) {
                *to = u32::from_le_bytes([from[0], from[1], from[2], from[3]]);
            }
        }
        top += rows;
    }
    Ok(area)
}
