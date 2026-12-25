//! Where windows are, and what the mouse and the keys do to them.

use std::time::{Duration, Instant};

use super::look::{self, BOTTOM, LEFT, RIGHT, TITLE, TOP};
use super::panels::MARGIN;
use super::{ClientId, Desktop, ON_SCREEN, Wish};
use crate::picture::Area;
use crate::protocol::{keyboard, pointer, toplevel, wm_base, xdg_surface};
use crate::wire::Arguments;

/// How far around a window its edges can be got hold of, and how far from a
/// corner it's both of them.
const EDGE: i32 = 6;
const CORNER: i32 = 16;
/// The smallest inside, whatever the program would do.
const SMALLEST: (i32, i32) = (120, 40);
/// Who doesn't answer for so long after being asked to close is shut out by
/// the next try.
const PATIENCE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Normal,
    Maximized,
    Fullscreen,
}

pub struct Window {
    pub client: ClientId,
    /// The program's numbers for its parts.
    pub surface: u32,
    pub xdg_surface: u32,
    pub toplevel: u32,
    /// The program leaves the frame to the desktop.
    pub framed: bool,
    pub title: String,
    /// Its program's name.
    pub app: String,
    /// Which it was of those that were opened, for its place on the dock.
    pub number: usize,
    /// Its corner, with the frame.
    pub x: i32,
    pub y: i32,
    /// The inside, and which part of the picture that is.
    pub width: i32,
    pub height: i32,
    pub from: (i32, i32),
    /// What the program said about it (`set_window_geometry`).
    pub part: Option<Area>,
    pub mode: Mode,
    /// What the mode is to be, once the program draws for it.
    pub wanted: Mode,
    /// Where and how large it was before it filled the screen.
    pub before: Option<Area>,
    pub least: (i32, i32),
    pub most: (i32, i32),
    /// It has something to show.
    pub open: bool,
    /// Put away, by its button: only the dock has it still.
    pub away: bool,
    /// Configurations that it hasn't acknowledged yet, and the mode in each;
    /// and what it has since the last picture.
    pub asked: Vec<(u32, Mode)>,
    pub taken: Option<Mode>,
    pub configured: bool,
    /// The size it was asked for last.
    pub size_asked: (i32, i32),
    /// A picture of that size hasn't come yet.
    pub waiting: bool,
    /// While it's pulled at an edge: which stay where they are, and where.
    pub anchor: Option<(u32, Area)>,
    /// Since when it hasn't answered a ping.
    pub silent: Option<(u32, Instant)>,
}

impl Window {
    pub fn is_visible(&self) -> bool {
        self.open && !self.away
    }

    pub fn bar(&self) -> i32 {
        if self.framed && self.mode != Mode::Fullscreen { TITLE } else { 0 }
    }

    /// All of it, with the frame.
    pub fn outer(&self) -> Area {
        Area::new(self.x, self.y, self.width, self.height + self.bar())
    }

    /// Everything that changes with it on the screen.
    pub fn reach(&self) -> Area {
        look::reach(self.outer())
    }

    fn fitting(&self, width: i32, height: i32) -> (i32, i32) {
        let one = |size: i32, least: i32, most: i32, smallest: i32| {
            let least = least.max(smallest);
            size.clamp(least, if most > 0 { most.max(least) } else { i32::MAX })
        };
        (one(width, self.least.0, self.most.0, SMALLEST.0), one(height, self.least.1, self.most.1, SMALLEST.1))
    }
}

/// What the mouse has hold of, from a button's press to its release.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Grab {
    None,
    /// The inside of the window that the pointer is over.
    Inside,
    /// A window (by its program and surface), and where on it.
    Move((ClientId, u32), i32, i32),
    /// Its edges, and where the pointer and the window were.
    Resize((ClientId, u32), u32, (i32, i32), Area),
    /// One of the buttons on its bar.
    Button((ClientId, u32), usize),
    /// Text in the menu's field, which is being chosen.
    Find,
    /// Something that needs no more than the press.
    Nothing,
}

/// What's at some place on the screen.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    Inside,
    /// One of its menus: which of all.
    Popup(usize),
    Bar,
    Button(usize),
    Edge(u32),
}

pub(super) const LEFT_BUTTON: u32 = 0x110;
const RIGHT_BUTTON: u32 = 0x111;
pub(super) const MIDDLE_BUTTON: u32 = 0x112;
const TAB: u32 = 15;
const F4: u32 = 62;
const CAPS_LOCK: u32 = 58;
const ALT: u32 = 56;
const WINDOWS: [u32; 2] = [125, 126];
/// Those that only mean something with others, or lock.
const HELD: [u32; 11] = [29, 97, 42, 54, 56, 100, 125, 126, 58, 69, 70];

impl Desktop {
    pub(super) fn index_of(&self, key: (ClientId, u32)) -> Option<usize> {
        self.windows.iter().position(|window| (window.client, window.surface) == key)
    }

    /// It's to be drawn again, with what belongs to it.
    fn change_window(&mut self, index: usize) {
        self.change(self.windows[index].reach());
        self.change_popups_of(index);
    }

    /// Which window is in front.
    pub(super) fn front(&self) -> Option<usize> {
        self.windows.iter().rposition(Window::is_visible)
    }

    pub(super) fn draw_window(&mut self, index: usize, area: Area) {
        let window = &self.windows[index];
        if !window.is_visible() || window.reach().within(area).is_empty() {
            return;
        }
        let Some((picture, clear)) = self.clients.get(&window.client).and_then(|client| client.surfaces.get(&window.surface)?.looks()) else { return };
        let key = (window.client, window.surface);
        let (x, y) = (self.pointer.0 - window.x, self.pointer.1 - window.y);
        let pressed = match self.grab {
            Grab::Button(of, which) if of == key => Some(which),
            _ => None,
        };
        let (sign, palette) = (self.sign_of(window), self.palette);
        look::draw_window(&mut self.shown, &look::Frame {
            outer: window.outer(),
            bar: window.bar() > 0,
            filling: window.mode == Mode::Fullscreen,
            title: &window.title,
            in_front: self.focus == Some(key),
            sign: &sign,
            palette: &palette,
            on: self.lit.filter(|(of, _)| *of == key).map(|(_, which)| which),
            pressed: pressed.filter(|&which| look::button_at(x, y) == Some(which)),
            inside: picture,
            clear,
            from: window.from,
        }, area);
    }

    /// The window at (`x`, `y`), and what of it.
    fn window_at(&self, x: i32, y: i32) -> Option<(usize, Part)> {
        if self.is_on_panel(x, y) {
            return None;
        }
        self.windows.iter().enumerate().rev().filter(|(_, window)| window.is_visible()).find_map(|(index, window)| {
            let outer = window.outer();
            let part = if let Some(popup) = self.popup_at(index, x, y) {
                Part::Popup(popup)
            } else if outer.has(x, y) {
                if y >= outer.top + window.bar() {
                    Part::Inside
                } else {
                    look::button_at(x - outer.left, y - outer.top).map_or(Part::Bar, Part::Button)
                }
            } else if window.framed && window.mode == Mode::Normal && outer.grown(EDGE).has(x, y) {
                let mut edges = 0;
                // Near a corner it's both.
                let near = |at: i32, low: i32, high: i32, (first, last): (u32, u32), reach: i32| {
                    if at < low + reach { first } else if at >= high - reach { last } else { 0 }
                };
                let beside = !(outer.left..outer.right).contains(&x);
                let above = !(outer.top..outer.bottom).contains(&y);
                edges |= near(x, outer.left, outer.right, (LEFT, RIGHT), if above { CORNER } else { 0 });
                edges |= near(y, outer.top, outer.bottom, (TOP, BOTTOM), if beside { CORNER } else { 0 });
                Part::Edge(edges)
            } else {
                return None;
            };
            Some((index, part))
        })
    }

    // --------------------------------------------------------------
    // Coming, going, and being in front.
    // --------------------------------------------------------------

    /// It has its first picture.
    pub(super) fn open_window(&mut self, index: usize) {
        // Each a bit further right and down than the last, so that something
        // of all can be seen, but with all of it on the screen if it fits.
        const STEP: (i32, i32) = (56, 42);
        let place = self.opened as i32 % 7;
        self.opened += 1;
        // (Over the dock, if it isn't too high for that.)
        let (width, height, room, lowest) = (self.width, self.height, self.room(), self.dock_top() - MARGIN);
        let window = &mut self.windows[index];
        window.open = true;
        window.number = self.opened;
        let outer = window.outer();
        window.x = (width / 10 + place * STEP.0).clamp(room.left, (room.right - outer.width()).max(room.left));
        window.y = (height / 10 + place * STEP.1).clamp(room.top, (lowest - outer.height()).max(room.top));
        let (who, id) = (window.client, window.surface);
        let screens = self.clients.get(&who).map(|client| client.outputs()).unwrap_or_default();
        for screen in screens {
            self.say(who, id, ON_SCREEN, Arguments::new().number(screen));
        }
        self.bring_to_front(index);
    }

    /// It has nothing to show any more.
    pub(super) fn close_window(&mut self, index: usize) {
        self.change_window(index);
        let window = &mut self.windows[index];
        (window.open, window.away, window.configured, window.anchor, window.before) = (false, false, false, None, None);
        (window.mode, window.wanted, window.taken) = (Mode::Normal, Mode::Normal, None);
        window.asked.clear();
        self.look_again();
    }

    pub(super) fn remove_window(&mut self, index: usize) {
        self.change_window(index);
        self.orphan((self.windows[index].client, self.windows[index].surface));
        let window = self.windows.remove(index);
        let key = (window.client, window.surface);
        self.forget_surface(key);
        self.lit = self.lit.filter(|(of, _)| *of != key);
        self.look_again();
    }

    /// It's gone, so nothing is told about it any more.
    pub(super) fn forget_surface(&mut self, key: (ClientId, u32)) {
        if matches!(self.grab, Grab::Move(of, ..) | Grab::Resize(of, ..) | Grab::Button(of, _) if of == key) || self.grab == Grab::Inside && self.over == Some(key) {
            self.grab = Grab::Nothing;
        }
        self.over = self.over.filter(|over| *over != key);
        self.focus = self.focus.filter(|focus| *focus != key);
        self.types = self.types.filter(|types| *types != key);
    }

    pub(super) fn bring_to_front(&mut self, index: usize) {
        let mut window = self.windows.remove(index);
        window.away = false;
        self.windows.push(window);
        self.change_window(self.windows.len() - 1);
        self.look_again();
    }

    fn put_away(&mut self, index: usize) {
        self.windows[index].away = true;
        self.change_window(index);
        self.look_again();
    }

    /// See who's in front now, and over whom the pointer is.
    pub(super) fn look_again(&mut self) {
        let front = self.front().map(|index| (self.windows[index].client, self.windows[index].surface));
        self.dismiss_behind();
        let before = std::mem::replace(&mut self.focus, front);
        let types = self.who_types();
        let typed = std::mem::replace(&mut self.types, types);
        if types != typed
            && let Some((who, surface)) = typed
        {
            let serial = self.next_serial();
            for id in self.keyboards(who) {
                self.say(who, id, keyboard::LEAVE, Arguments::new().number(serial).number(surface));
            }
        }
        if front != before {
            for index in [before, front].into_iter().flatten().filter_map(|key| self.index_of(key)).collect::<Vec<_>>() {
                self.change_window(index);
                let (width, height) = self.windows[index].size_asked;
                self.configure(index, width, height);
            }
        }
        if types != typed {
            if let Some((who, _)) = types {
                // (First what it could paste.)
                if typed.is_none_or(|(before, _)| before != who) {
                    self.offer(who);
                }
                for id in self.keyboards(who) {
                    self.give_keys(who, id);
                }
            }
        }
        self.look_under_pointer();
    }

    // --------------------------------------------------------------
    // Sizes.
    // --------------------------------------------------------------

    /// Ask a program for a size: 0 if it may choose. The rest that it should
    /// know goes with it.
    pub(super) fn configure(&mut self, index: usize, width: i32, height: i32) {
        let window = &self.windows[index];
        if !window.configured {
            return; // It hasn't asked yet.
        }
        let key = (window.client, window.surface);
        let mut states = Vec::new();
        match window.wanted {
            Mode::Normal => {}
            Mode::Maximized => states.push(toplevel::MAXIMIZED),
            Mode::Fullscreen => states.push(toplevel::FULLSCREEN),
        }
        if matches!(self.grab, Grab::Resize(of, ..) if of == key) {
            states.push(toplevel::RESIZING);
        }
        if self.focus == Some(key) {
            states.push(toplevel::ACTIVATED);
        }
        let states: Vec<u8> = states.into_iter().flat_map(u32::to_le_bytes).collect();
        let (who, top, xdg) = (window.client, window.toplevel, window.xdg_surface);
        let serial = self.next_serial();
        self.say(who, top, toplevel::CONFIGURE, Arguments::new().signed(width).signed(height).array(&states));
        self.say(who, xdg, xdg_surface::CONFIGURE, Arguments::new().number(serial));
        let window = &mut self.windows[index];
        window.size_asked = (width, height);
        window.asked.push((serial, window.wanted));
        if window.asked.len() > 100 {
            window.asked.remove(0); // It doesn't care.
        }
    }

    pub(super) fn set_mode(&mut self, index: usize, mode: Mode) {
        let (screen_width, screen_height, room) = (self.width, self.height, self.room());
        let window = &mut self.windows[index];
        if window.wanted == mode {
            // It's to be told in any case.
            let (width, height) = window.size_asked;
            return self.configure(index, width, height);
        }
        if window.wanted == Mode::Normal && window.open {
            window.before = Some(Area::new(window.x, window.y, window.width, window.height));
        }
        window.wanted = mode;
        window.anchor = None;
        let (width, height) = match mode {
            Mode::Normal => window.before.map_or((0, 0), |area| (area.width(), area.height())),
            Mode::Maximized => (room.width(), room.height() - if window.framed { TITLE } else { 0 }),
            Mode::Fullscreen => (screen_width, screen_height),
        };
        self.configure(index, width, height);
    }

    /// A window's program has drawn it, with an inside of this size.
    pub(super) fn drawn(&mut self, index: usize, width: i32, height: i32, from: (i32, i32)) {
        let room = self.room();
        let window = &mut self.windows[index];
        let (old, old_mode) = (window.reach(), window.mode);
        window.waiting = false;
        let mode = window.taken.take().unwrap_or(window.mode);
        if mode != window.mode {
            window.mode = mode;
            match (mode, window.before) {
                (Mode::Normal, Some(area)) => {
                    (window.x, window.y) = (area.left, area.top);
                    window.before = None;
                }
                (Mode::Normal, None) => {}
                (Mode::Maximized, _) => (window.x, window.y) = (room.left, room.top),
                (Mode::Fullscreen, _) => (window.x, window.y) = (0, 0),
            }
        }
        (window.width, window.height, window.from) = (width, height, from);
        if let Some((edges, area)) = window.anchor {
            // The other edges stay where they are.
            if edges & LEFT != 0 {
                window.x = area.right - width;
            }
            if edges & TOP != 0 {
                window.y = area.bottom - height - window.bar();
            }
        }
        let new = window.reach();
        // (Two modes can differ in the frame alone.)
        if window.is_visible() && (old != new || old_mode != window.mode) {
            self.change(old);
            self.change(new);
            if self.has_popups(index) {
                self.refresh(); // They're somewhere else now.
            }
            self.look_under_pointer();
        }
        self.pull(index);
    }

    /// While an edge is pulled: ask for the size that the pointer says, one
    /// at a time.
    fn pull(&mut self, index: usize) {
        let window = &self.windows[index];
        let Grab::Resize(key, edges, from, area) = self.grab else { return };
        if key != (window.client, window.surface) || window.waiting {
            return;
        }
        // (Its bar doesn't go under the islands.)
        let highest = if edges & TOP != 0 { self.room().top - area.top } else { i32::MIN };
        let (x, y) = (self.pointer.0 - from.0, (self.pointer.1 - from.1).max(highest));
        let along = |size: i32, moved: i32, first: u32, last: u32| {
            if edges & first != 0 { size - moved } else if edges & last != 0 { size + moved } else { size }
        };
        let size = window.fitting(along(area.width(), x, LEFT, RIGHT), along(area.height() - window.bar(), y, TOP, BOTTOM));
        if size != window.size_asked {
            self.configure(index, size.0, size.1);
            self.windows[index].waiting = true;
        }
    }

    // --------------------------------------------------------------
    // The mouse.
    // --------------------------------------------------------------

    pub fn move_by(&mut self, x: i32, y: i32) {
        self.move_to(self.pointer.0.saturating_add(x), self.pointer.1.saturating_add(y));
    }

    pub fn move_to(&mut self, x: i32, y: i32) {
        let to = (x.clamp(0, self.width - 1), y.clamp(0, self.height - 1));
        if to == self.pointer {
            return;
        }
        self.change(look::pointer_reach(self.pointer.0, self.pointer.1));
        self.pointer = to;
        self.change(look::pointer_reach(to.0, to.1));
        match self.grab {
            Grab::Move(key, x, y) => {
                let Some(index) = self.index_of(key) else { return };
                let window = &self.windows[index];
                if window.mode != Mode::Normal || window.wanted != Mode::Normal {
                    return self.pull_down(index, x);
                }
                self.change_window(index);
                let (lowest, top) = (self.dock_top() - TITLE, self.room().top);
                let window = &mut self.windows[index];
                // (Its bar stays in reach, between the islands and the dock.)
                (window.x, window.y) = (to.0 - x, (to.1 - y).clamp(top, lowest.max(top)));
                window.anchor = None;
                self.change_window(index);
            }
            Grab::Resize(key, ..) => {
                if let Some(index) = self.index_of(key) {
                    self.pull(index);
                }
            }
            Grab::Button(key, _) => {
                if let Some(index) = self.index_of(key) {
                    self.change_window(index);
                }
            }
            Grab::Find => self.press_find(true),
            Grab::None | Grab::Inside | Grab::Nothing => {
                self.point_at_panels();
                self.look_under_pointer();
                if let Some((who, surface)) = self.over
                    && let Some((x, y)) = self.place_on(surface, who)
                {
                    let time = self.time();
                    for id in self.pointers(who) {
                        self.say(who, id, pointer::MOTION, Arguments::new().number(time).fraction(x).fraction(y));
                        self.end_group(who, id);
                    }
                }
            }
        }
    }

    /// A window that fills the screen is pulled by its bar: it's as large as
    /// before again, under the pointer.
    fn pull_down(&mut self, index: usize, on_bar: i32) {
        let (pointer, room) = (self.pointer, self.room());
        let window = &mut self.windows[index];
        if window.wanted == Mode::Normal {
            return; // It's about to be.
        }
        if let Some(before) = window.before {
            // At the same place on the bar, relatively.
            let left = pointer.0 - on_bar * before.width() / room.width().max(1);
            window.before = Some(Area::new(left, room.top, before.width(), before.height()));
            let key = (window.client, window.surface);
            self.grab = Grab::Move(key, pointer.0 - left, pointer.1 - room.top);
        }
        self.set_mode(index, Mode::Normal);
    }

    /// Where on a surface the pointer is.
    fn place_on(&self, surface: u32, who: ClientId) -> Option<(f64, f64)> {
        let (root, (x, y)) = self.root_layer((who, surface))?;
        let (_, (left, top)) = self.shown_at(root)?;
        Some(((self.pointer.0 - left - x) as f64, (self.pointer.1 - top - y) as f64))
    }

    /// Where one sees a window's or a menu's surface, and where its corner is
    /// (which may be outside of that).
    pub(super) fn shown_at(&self, key: (ClientId, u32)) -> Option<(Area, (i32, i32))> {
        let Some(index) = self.index_of(key) else {
            let area = self.popup_area(self.popup_of(key)?)?;
            return Some((area, (area.left, area.top)));
        };
        let window = &self.windows[index];
        let top = window.y + window.bar();
        Some((Area { top, ..window.outer() }, (window.x - window.from.0, top - window.from.1)))
    }

    /// See what the pointer is over, and tell those it left and came to.
    pub(super) fn look_under_pointer(&mut self) {
        if self.grab != Grab::None {
            return; // Whoever has it keeps it.
        }
        let found = self.window_at(self.pointer.0, self.pointer.1);
        let shape = match found {
            Some((_, Part::Edge(edges))) => edges,
            _ => 0,
        };
        if shape != self.shape {
            self.shape = shape;
            self.change(look::pointer_reach(self.pointer.0, self.pointer.1));
        }
        // The button that it's on lights up.
        let lit = found.and_then(|(index, part)| match part {
            Part::Button(which) => Some(((self.windows[index].client, self.windows[index].surface), which)),
            _ => None,
        });
        if lit != self.lit {
            for index in [std::mem::replace(&mut self.lit, lit), lit].into_iter().flatten().filter_map(|(key, _)| self.index_of(key)).collect::<Vec<_>>() {
                let outer = self.windows[index].outer();
                self.change(Area { bottom: outer.top + TITLE, ..outer });
            }
        }
        let over = found.and_then(|(index, part)| match part {
            Part::Inside => Some(self.layer_under_pointer((self.windows[index].client, self.windows[index].surface))),
            Part::Popup(popup) => Some(self.layer_under_pointer(self.popup_key(popup))),
            _ => None,
        });
        if over == self.over {
            return;
        }
        if let Some((who, surface)) = std::mem::replace(&mut self.over, over) {
            let serial = self.next_serial();
            for id in self.pointers(who) {
                self.say(who, id, pointer::LEAVE, Arguments::new().number(serial).number(surface));
                self.end_group(who, id);
            }
        }
        if let Some((who, _)) = over {
            for id in self.pointers(who) {
                self.enter(who, id);
            }
        }
    }

    /// Tell pointer `id` of `who` that it's over a surface, if it is.
    pub(super) fn enter(&mut self, who: ClientId, id: u32) {
        if let Some((of, surface)) = self.over
            && of == who
            && let Some((x, y)) = self.place_on(surface, who)
        {
            let serial = self.next_serial();
            self.say(who, id, pointer::ENTER, Arguments::new().number(serial).number(surface).fraction(x).fraction(y));
            self.end_group(who, id);
        }
    }

    /// What belongs together is complete.
    fn end_group(&mut self, who: ClientId, id: u32) {
        if self.clients.get(&who).is_some_and(|client| client.version(id) >= 5) {
            self.say(who, id, pointer::FRAME, Arguments::new());
        }
    }

    pub fn button(&mut self, code: u32, down: bool) {
        self.tapped = false;
        if down == self.buttons.contains(&code) {
            return;
        }
        if down { self.buttons.push(code) } else { self.buttons.retain(|button| *button != code) }
        if down && self.grab == Grab::None {
            self.press(code);
        } else if self.grab == Grab::Inside {
            self.pass_button(code, down);
        }
        if self.buttons.is_empty() {
            self.let_go();
        }
    }

    fn pass_button(&mut self, code: u32, down: bool) {
        let Some((who, _)) = self.over else { return };
        let (serial, time) = (self.next_serial(), self.time());
        for id in self.pointers(who) {
            self.say(who, id, pointer::BUTTON, Arguments::new().number(serial).number(time).number(code).number(down as u32));
            self.end_group(who, id);
        }
    }

    /// The first button goes down.
    fn press(&mut self, code: u32) {
        self.grab = Grab::Nothing;
        let (x, y) = self.pointer;
        let found = self.window_at(x, y);
        self.press_beside_popups(found.filter(|(_, part)| matches!(part, Part::Inside | Part::Popup(_))).map(|(index, _)| self.windows[index].client));
        // The desktop's own are in front of everything.
        if self.press_panel(code) {
            return;
        }
        let Some((index, part)) = self.window_at(x, y) else {
            if code == RIGHT_BUTTON {
                self.wishes.push(Wish::Terminal);
            }
            return;
        };
        let key = (self.windows[index].client, self.windows[index].surface);
        if matches!(part, Part::Inside | Part::Popup(_)) {
            // (Before it's in front: which may tell it that the pointer came.)
            self.grab = Grab::Inside;
        }
        if self.focus != Some(key) {
            self.bring_to_front(index);
        }
        let Some(index) = self.index_of(key) else { return };
        let window = &self.windows[index];
        match part {
            Part::Inside | Part::Popup(_) => self.pass_button(code, true),
            _ if code != LEFT_BUTTON => {}
            Part::Button(which) => {
                self.grab = Grab::Button(key, which);
                self.change_window(index);
            }
            Part::Bar => {
                const TWICE: Duration = Duration::from_millis(400);
                let twice = self.clicked.is_some_and(|(when, at_x, at_y)| when.elapsed() < TWICE && (x - at_x).abs() < 5 && (y - at_y).abs() < 5);
                if twice {
                    self.clicked = None;
                    return self.toggle_maximized(index);
                }
                self.clicked = Some((Instant::now(), x, y));
                self.grab = Grab::Move(key, x - window.x, y - window.y);
            }
            Part::Edge(edges) => self.take_edges(index, edges),
        }
    }

    fn take_edges(&mut self, index: usize, edges: u32) {
        let window = &mut self.windows[index];
        let outer = window.outer();
        window.anchor = Some((edges, outer));
        window.size_asked = (window.width, window.height);
        self.grab = Grab::Resize((window.client, window.surface), edges, self.pointer, outer);
        self.shape = edges;
        self.change(look::pointer_reach(self.pointer.0, self.pointer.1));
    }

    /// A program asks for its window to be moved, or pulled at `edges`, with
    /// the button that's down on it now.
    pub(super) fn hand_over(&mut self, index: usize, edges: u32) {
        let key = (self.windows[index].client, self.windows[index].surface);
        let Some(over) = self.over.filter(|&over| self.grab == Grab::Inside && self.root_layer(over).is_some_and(|(root, _)| root == key)) else {
            return; // It was let go already.
        };
        self.leave(over);
        if edges != 0 {
            if self.windows[index].mode == Mode::Normal {
                self.take_edges(index, edges);
            }
        } else {
            let window = &self.windows[index];
            self.grab = Grab::Move(key, self.pointer.0 - window.x, self.pointer.1 - window.y);
        }
    }

    /// The desktop has the pointer now, and not this program.
    fn leave(&mut self, (who, surface): (ClientId, u32)) {
        self.over = None;
        let serial = self.next_serial();
        for id in self.pointers(who) {
            self.say(who, id, pointer::LEAVE, Arguments::new().number(serial).number(surface));
            self.end_group(who, id);
        }
    }

    /// The last button is up.
    fn let_go(&mut self) {
        match std::mem::replace(&mut self.grab, Grab::None) {
            Grab::Button(key, which) => {
                if let Some(index) = self.index_of(key) {
                    let window = &self.windows[index];
                    let still = look::button_at(self.pointer.0 - window.x, self.pointer.1 - window.y) == Some(which);
                    self.change_window(index);
                    match which {
                        _ if !still => {}
                        look::CLOSE => self.ask_to_close(index),
                        look::PUT_AWAY => self.put_away(index),
                        _ => self.toggle_maximized(index),
                    }
                }
            }
            Grab::Resize(key, ..) => {
                if let Some(index) = self.index_of(key) {
                    // It isn't pulled any more, which it should know.
                    let (width, height) = self.windows[index].size_asked;
                    self.configure(index, width, height);
                }
            }
            _ => {}
        }
        self.look_under_pointer();
    }

    pub(super) fn toggle_maximized(&mut self, index: usize) {
        let mode = if self.windows[index].wanted == Mode::Normal { Mode::Maximized } else { Mode::Normal };
        self.set_mode(index, mode);
    }

    pub(super) fn put_away_from(&mut self, index: usize) {
        if self.windows[index].is_visible() {
            self.put_away(index);
        }
    }

    /// The red button. If the program hasn't answered since the last time,
    /// it's shut out.
    fn ask_to_close(&mut self, index: usize) {
        let window = &self.windows[index];
        let (who, top) = (window.client, window.toplevel);
        if window.silent.is_some_and(|(_, since)| since.elapsed() > PATIENCE) {
            return self.forget(who);
        }
        self.say(who, top, toplevel::CLOSE, Arguments::new());
        if self.windows[index].silent.is_none()
            && let Some(base) = self.clients.get(&who).and_then(|client| client.base())
        {
            let serial = self.next_serial();
            self.say(who, base, wm_base::PING, Arguments::new().number(serial));
            self.windows[index].silent = Some((serial, Instant::now()));
        }
    }

    /// The wheel: up is more than 0.
    pub fn wheel(&mut self, steps: i32) {
        /// How far a step goes, and that a wheel did it.
        const STEP: f64 = 15.0;
        const WHEEL: u32 = 0;
        const DOWN: u32 = 0;
        if self.wheel_menu(steps) {
            return;
        }
        let Some((who, _)) = self.over else { return };
        let time = self.time();
        for id in self.pointers(who) {
            if self.clients.get(&who).is_some_and(|client| client.version(id) >= 5) {
                self.say(who, id, pointer::AXIS_SOURCE, Arguments::new().number(WHEEL));
                self.say(who, id, pointer::AXIS_DISCRETE, Arguments::new().number(DOWN).signed(-steps));
            }
            self.say(who, id, pointer::AXIS, Arguments::new().number(time).number(DOWN).fraction(-steps as f64 * STEP));
            self.end_group(who, id);
        }
    }

    // --------------------------------------------------------------
    // The keyboard.
    // --------------------------------------------------------------

    /// Shift, Caps Lock, Control, Alt and the Windows key, as bits.
    pub(super) fn modifiers(&self) -> (u32, u32) {
        const WHICH: [(u32, u32); 8] = [(42, 1), (54, 1), (29, 4), (97, 4), (56, 8), (100, 8), (125, 64), (126, 64)];
        let down = WHICH.iter().filter(|(key, _)| self.keys.contains(key)).fold(0, |all, (_, bit)| all | bit);
        (down, (self.capitals as u32) << 1)
    }

    fn say_modifiers(&mut self, who: ClientId, id: u32) {
        let serial = self.next_serial();
        let (down, locked) = self.modifiers();
        self.say(who, id, keyboard::MODIFIERS, Arguments::new().number(serial).number(down).number(0).number(locked).number(0));
    }

    /// Tell keyboard `id` of `who` that the keys go to it, if they do.
    pub(super) fn give_keys(&mut self, who: ClientId, id: u32) {
        let Some((of, surface)) = self.types else { return };
        if of != who {
            return;
        }
        let serial = self.next_serial();
        let keys: Vec<u8> = self.keys.iter().flat_map(|key| key.to_le_bytes()).collect();
        self.say(who, id, keyboard::ENTER, Arguments::new().number(serial).number(surface).array(&keys));
        self.say_modifiers(who, id);
    }

    /// A key, by Linux's number. (Programs see to repeating themselves.)
    pub fn key(&mut self, code: u32, down: bool) {
        if down == self.keys.contains(&code) {
            return;
        }
        if WINDOWS.contains(&code) {
            if !down && std::mem::take(&mut self.tapped) {
                self.toggle_menu();
            } else {
                self.tapped = down;
            }
        } else if down {
            self.tapped = false;
        }
        let before = self.modifiers();
        let with_alt = self.keys.contains(&ALT);
        if down && with_alt && (code == TAB || code == F4) {
            // (Its release then isn't passed on either.)
            self.close_panels();
            match (code, self.front()) {
                (TAB, _) => self.next_window(),
                (_, Some(index)) => self.ask_to_close(index),
                _ => {}
            }
            return;
        }
        if down && !HELD.contains(&code) && self.key_for_panels(code) {
            return;
        }
        if down { self.keys.push(code) } else { self.keys.retain(|key| *key != code) }
        self.capitals ^= down && code == CAPS_LOCK;
        let changed = self.modifiers() != before;
        let Some((who, _)) = self.types else { return };
        let (serial, time) = (self.next_serial(), self.time());
        for id in self.keyboards(who) {
            self.say(who, id, keyboard::KEY, Arguments::new().number(serial).number(time).number(code).number(down as u32));
            if changed {
                self.say_modifiers(who, id);
            }
        }
    }

    /// The one furthest behind comes to the front, so that all have a turn.
    fn next_window(&mut self) {
        if let Some(index) = self.windows.iter().position(|window| window.open) {
            self.bring_to_front(index);
        }
    }

    /// The kernel had more to tell than there was room for: what's down isn't
    /// known any more.
    pub fn lost_track(&mut self) {
        for key in self.keys.clone() {
            self.key(key, false);
        }
        for button in self.buttons.clone() {
            self.button(button, false);
        }
    }
}
