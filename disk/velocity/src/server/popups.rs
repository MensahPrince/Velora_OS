//! Menus, lists to choose from, and hints: small windows of a program's that
//! belong to a larger one, or to another of these. They're in front of it, go
//! where it goes, and have no frame.
//!
//! The program says where one is to be by rules (`xdg_positioner`), so that
//! the desktop can keep it on the screen. One that was opened by a click or a
//! key can ask for the keyboard too (`grab`): it's closed by the next click
//! elsewhere.

use super::panels::MARGIN;
use super::requests::{Fault, fault};
use super::windows::Window;
use super::{ClientId, Desktop, ON_SCREEN, look};
use crate::picture::Area;
use crate::protocol::{popup, positioner, wm_base, xdg_surface};
use crate::wire::{Arguments, Reader};

/// Where one is to be, by its program.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Rules {
    size: (i32, i32),
    /// What it belongs to, such as a button: from the corner of the window.
    beside: Option<Area>,
    /// At which edge or corner of that, and in which direction from there:
    /// numbers of the protocol's (see `sides`).
    anchor: u32,
    gravity: u32,
    /// What may be done if it doesn't fit there, as bits.
    adjust: u32,
    offset: (i32, i32),
}

const SLIDE: u32 = 1;
const FLIP: u32 = 4;
const RESIZE: u32 = 16;

/// Which way an anchor or a gravity goes, across and down: -1, 0 or 1.
fn sides(which: u32) -> (i32, i32) {
    match which {
        1 => (0, -1),
        2 => (0, 1),
        3 => (-1, 0),
        4 => (1, 0),
        5 => (-1, -1),
        6 => (-1, 1),
        7 => (1, -1),
        8 => (1, 1),
        _ => (0, 0),
    }
}

/// Where it begins along one axis, and how long it is. `beside` and `room`
/// are from where to where; `adjust` has the axis's bits.
fn along(size: i32, beside: (i32, i32), (anchor, gravity): (i32, i32), offset: i32, room: (i32, i32), adjust: u32) -> (i32, i32) {
    let begin = |anchor: i32, gravity: i32| {
        let at = match anchor {
            -1 => beside.0,
            0 => beside.0 + (beside.1 - beside.0) / 2,
            _ => beside.1,
        };
        let from = match gravity {
            -1 => at - size,
            0 => at - size / 2,
            _ => at,
        };
        from + offset
    };
    let fits = |at: i32| at >= room.0 && at + size <= room.1;
    let mut at = begin(anchor, gravity);
    if !fits(at) && adjust & FLIP != 0 {
        let other = begin(-anchor, -gravity);
        if fits(other) {
            at = other;
        }
    }
    if !fits(at) && adjust & SLIDE != 0 {
        // (Rather its beginning than its end, if it's too large.)
        at = at.min(room.1 - size).max(room.0);
    }
    let mut end = at + size;
    if !fits(at) && adjust & RESIZE != 0 && at.max(room.0) < end.min(room.1) {
        (at, end) = (at.max(room.0), end.min(room.1));
    }
    (at, end - at)
}

impl Rules {
    /// What a program says about them. None for a request that isn't there.
    pub fn set(&mut self, id: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        // Far more than any screen, and it can be added up without a care.
        const FAR: i32 = 1 << 20;
        let mut next = || arguments.signed();
        let mut pair = || Some((next()?.clamp(-FAR, FAR), next()?.clamp(-FAR, FAR)));
        let wrong = |what: &str| Some(fault(id, positioner::INVALID_INPUT, what));
        match code {
            positioner::SET_SIZE => {
                self.size = pair()?;
                if self.size.0 < 1 || self.size.1 < 1 {
                    return wrong("it has to have a size");
                }
            }
            positioner::SET_ANCHOR_RECT => {
                let (from, size) = (pair()?, pair()?);
                if size.0 < 0 || size.1 < 0 {
                    return wrong("a size less than nothing");
                }
                self.beside = Some(Area::new(from.0, from.1, size.0, size.1));
            }
            positioner::SET_ANCHOR | positioner::SET_GRAVITY => {
                let side = next()? as u32;
                if side > positioner::LAST_SIDE {
                    return wrong("no such side");
                }
                *(if code == positioner::SET_ANCHOR { &mut self.anchor } else { &mut self.gravity }) = side;
            }
            positioner::SET_ADJUSTMENT => self.adjust = next()? as u32,
            positioner::SET_OFFSET => self.offset = pair()?,
            // About windows that change while it's open: it stays as it is.
            positioner::SET_REACTIVE | positioner::SET_PARENT_SIZE | positioner::SET_PARENT_CONFIGURE => {}
            _ => return None,
        }
        Some(Ok(()))
    }

    /// They say all that has to be known.
    fn are_complete(&self) -> bool {
        self.size.0 > 0 && self.beside.is_some()
    }

    /// Where it is then, in a `room` that's seen from the same corner.
    fn place(&self, room: Area) -> Area {
        let beside = self.beside.unwrap_or(Area::NONE);
        let (anchor, gravity) = (sides(self.anchor), sides(self.gravity));
        let (x, width) = along(self.size.0, (beside.left, beside.right), (anchor.0, gravity.0), self.offset.0, (room.left, room.right), self.adjust);
        let (y, height) = along(self.size.1, (beside.top, beside.bottom), (anchor.1, gravity.1), self.offset.1, (room.top, room.bottom), self.adjust >> 1);
        Area::new(x, y, width, height)
    }
}

pub(super) struct Popup {
    client: ClientId,
    /// The program's numbers for its parts.
    pub surface: u32,
    xdg_surface: u32,
    id: u32,
    /// The surface that it belongs to. None if that's gone.
    parent: Option<u32>,
    rules: Rules,
    /// From the inside of what it belongs to.
    at: (i32, i32),
    /// Its picture's size, and which part is it: around that there can be a
    /// shadow.
    size: (i32, i32),
    part: Area,
    /// Places that it hasn't acknowledged yet, and the one it has since the
    /// last picture.
    asked: Vec<(u32, (i32, i32))>,
    taken: Option<(i32, i32)>,
    pub configured: bool,
    pub open: bool,
    /// It has the keys, and goes away with a click elsewhere.
    grabs: bool,
    /// The desktop has closed it, and the program is to take it away.
    pub done: bool,
}

impl Popup {
    fn key(&self) -> (ClientId, u32) {
        (self.client, self.surface)
    }

    fn is_open(&self) -> bool {
        self.open && !self.done
    }

    /// It may show a picture now.
    pub fn is_ready(&self) -> bool {
        self.done || self.configured && (self.open || self.taken.is_some())
    }
}

impl Desktop {
    pub(super) fn popup_of(&self, key: (ClientId, u32)) -> Option<usize> {
        self.popups.iter().position(|popup| popup.key() == key)
    }

    /// The window that it belongs to in the end, and how far its own inside
    /// is from the inside of that.
    fn root_of(&self, index: usize) -> Option<(usize, (i32, i32))> {
        let mut popup = &self.popups[index];
        let (mut x, mut y) = popup.at;
        // (There's no end if they belong to each other, which can't be.)
        for _ in 0..=self.popups.len() {
            let key = (popup.client, popup.parent?);
            if let Some(window) = self.index_of(key) {
                return Some((window, (x, y)));
            }
            popup = &self.popups[self.popup_of(key)?];
            (x, y) = (x + popup.at.0, y + popup.at.1);
        }
        None
    }

    /// Those that belong to a window, from behind to the front.
    fn popups_of(&self, window: usize) -> Vec<usize> {
        (0..self.popups.len()).filter(|&index| self.popups[index].is_open() && self.root_of(index).is_some_and(|(root, _)| root == window)).collect()
    }

    /// Where its picture is on the screen.
    fn popup_area(&self, index: usize) -> Option<Area> {
        let popup = &self.popups[index];
        let (window, (x, y)) = self.root_of(index)?;
        let (left, top) = self.windows[window].inside();
        Some(Area::new(left + x - popup.part.left, top + y - popup.part.top, popup.size.0, popup.size.1))
    }

    fn change_popup(&mut self, index: usize) {
        if let Some(area) = self.popup_area(index) {
            self.change(area);
        }
    }

    pub(super) fn change_popups_of(&mut self, window: usize) {
        self.popups_of(window).into_iter().for_each(|index| self.change_popup(index));
    }

    pub(super) fn has_popups(&self, window: usize) -> bool {
        !self.popups_of(window).is_empty()
    }

    pub(super) fn draw_popups(&mut self, window: usize, clip: Area) {
        if self.popups.is_empty() || !self.windows[window].is_visible() {
            return;
        }
        for index in self.popups_of(window) {
            let popup = &self.popups[index];
            if let Some(area) = self.popup_area(index)
                && let Some(content) = self.clients.get(&popup.client).and_then(|client| client.surfaces.get(&popup.surface)?.content.as_ref())
            {
                look::draw_clear(&mut self.shown, area, &content.picture, content.clear, clip);
            }
        }
    }

    /// Those that can be seen, by program and surface.
    pub(super) fn popups_shown(&self) -> Vec<(ClientId, u32)> {
        let is_shown = |index: usize| self.popups[index].is_open() && self.root_of(index).is_some_and(|(window, _)| self.windows[window].is_visible());
        (0..self.popups.len()).filter(|&index| is_shown(index)).map(|index| self.popups[index].key()).collect()
    }

    /// The one of this window that's at (`x`, `y`).
    pub(super) fn popup_at(&self, window: usize, x: i32, y: i32) -> Option<usize> {
        if self.popups.is_empty() {
            return None;
        }
        self.popups_of(window).into_iter().rev().find(|&index| {
            let popup = &self.popups[index];
            let Some(area) = self.popup_area(index).filter(|area| area.has(x, y)) else { return false };
            let (x, y) = (x - area.left, y - area.top);
            // A hint, say, leaves the mouse to what's under it.
            let says = self.clients.get(&popup.client).and_then(|client| client.surfaces.get(&popup.surface)?.takes_mouse(x, y));
            says.unwrap_or(popup.part.has(x, y))
        })
    }

    pub(super) fn popup_key(&self, index: usize) -> (ClientId, u32) {
        self.popups[index].key()
    }

    /// Who gets the keys: the last that asked for them, or the window in
    /// front.
    pub(super) fn who_types(&self) -> Option<(ClientId, u32)> {
        self.popups.iter().rev().find(|popup| popup.grabs && popup.is_open()).map(Popup::key).or(self.focus)
    }

    /// Before a press at `on`, which is a program's or nobody's: what was
    /// opened by another goes away. (Its own program sees to it by itself.)
    pub(super) fn press_beside_popups(&mut self, on: Option<ClientId>) {
        if self.popups.iter().any(|popup| popup.grabs && !popup.done && Some(popup.client) != on) {
            self.dismiss(|_, popup| popup.grabs && Some(popup.client) != on);
            self.look_again();
        }
    }

    /// Those that have the keys but whose window isn't in front any more go
    /// away.
    pub(super) fn dismiss_behind(&mut self) {
        let front = self.front();
        let behind: Vec<_> = (0..self.popups.len()).filter(|&index| self.root_of(index).map(|(window, _)| window) != front).map(|index| self.popups[index].key()).collect();
        self.dismiss(|_, popup| popup.grabs && behind.contains(&popup.key()));
    }

    /// Close some of them, and what belongs to them, from the front on.
    fn dismiss(&mut self, which: impl Fn(&Desktop, &Popup) -> bool) {
        let mut chosen: Vec<_> = self.popups.iter().filter(|popup| !popup.done && which(self, popup)).map(Popup::key).collect();
        // (One is always after what it belongs to.)
        for popup in &self.popups {
            if !popup.done && !chosen.contains(&popup.key()) && popup.parent.is_some_and(|parent| chosen.contains(&(popup.client, parent))) {
                chosen.push(popup.key());
            }
        }
        for index in (0..self.popups.len()).rev() {
            if !chosen.contains(&self.popups[index].key()) {
                continue;
            }
            if self.popups[index].open {
                self.change_popup(index);
            }
            self.popups[index].done = true;
            let (who, id) = (self.popups[index].client, self.popups[index].id);
            self.say(who, id, popup::DONE, Arguments::new());
        }
    }

    /// Surface `key` isn't a window or a popup any more, if it was a popup.
    pub(super) fn remove_popup(&mut self, key: (ClientId, u32)) {
        let Some(index) = self.popup_of(key) else { return };
        if self.popups[index].is_open() {
            self.change_popup(index);
        }
        self.orphan(key);
        self.popups.retain(|popup| popup.key() != key);
        self.forget_surface(key);
        self.look_again();
    }

    /// What `key` was is about to be gone: what belonged to it goes too.
    pub(super) fn orphan(&mut self, key: (ClientId, u32)) {
        let is_its = |popup: &Popup| (popup.client, popup.parent) == (key.0, Some(key.1));
        if !self.popups.iter().any(is_its) {
            return;
        }
        self.dismiss(|_, popup| is_its(popup));
        self.popups.iter_mut().filter(|popup| is_its(popup)).for_each(|popup| popup.parent = None);
    }

    pub(super) fn remove_popups_of_client(&mut self, who: ClientId) {
        while let Some(key) = self.popups.iter().rev().map(Popup::key).find(|key| key.0 == who) {
            self.remove_popup(key);
        }
    }

    /// `xdg_surface.get_popup`: `parent` is the surface it's to belong to.
    /// (What's wrong is about `base`, the program's `xdg_wm_base`.)
    pub(super) fn add_popup(&mut self, who: ClientId, base: u32, [surface, xdg_surface, id]: [u32; 3], parent: Option<u32>, rules: Rules) -> Result<(), Fault> {
        let there = parent.filter(|&parent| self.index_of((who, parent)).is_some() || self.popup_of((who, parent)).is_some());
        if there.is_none() {
            return fault(base, wm_base::INVALID_POPUP_PARENT, "it has to belong to a window");
        }
        if !rules.are_complete() {
            return fault(base, wm_base::INVALID_POSITIONER, "it doesn't say where");
        }
        self.popups.push(Popup {
            client: who,
            surface,
            xdg_surface,
            id,
            parent: there,
            rules,
            at: (0, 0),
            size: (0, 0),
            part: Area::NONE,
            asked: Vec::new(),
            taken: None,
            configured: false,
            open: false,
            grabs: false,
            done: false,
        });
        Ok(())
    }

    /// What a program asks of its popup `id`, which is `surface`. None for a
    /// request that isn't there.
    pub(super) fn on_popup(&mut self, who: ClientId, id: u32, surface: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let index = self.popup_of((who, surface));
        match code {
            popup::DESTROY => {
                self.remove_popup((who, surface));
                let client = self.clients.get_mut(&who)?;
                if let Some(surface) = client.surfaces.get_mut(&surface) {
                    surface.content = None;
                }
                client.remove(id);
            }
            popup::GRAB => {
                let Some(index) = index else { return Some(Ok(())) };
                if self.popups[index].open {
                    return Some(fault(id, popup::INVALID_GRAB, "it's open already"));
                }
                self.popups[index].grabs = true;
                // Only somebody whom one is using can have that.
                let front = self.front();
                if self.root_of(index).is_none_or(|(window, _)| Some(window) != front) || self.menu.is_some() || self.power.is_some() {
                    let key = self.popups[index].key();
                    self.dismiss(|_, popup| popup.key() == key);
                }
            }
            popup::REPOSITION => {
                let (number, token) = (arguments.number()?, arguments.number()?);
                let rules = self.clients.get(&who)?.rules(number)?;
                if !rules.are_complete() {
                    let base = self.clients.get(&who)?.base().unwrap_or(id);
                    return Some(fault(base, wm_base::INVALID_POSITIONER, "it doesn't say where"));
                }
                let Some(index) = index else { return Some(Ok(())) };
                self.popups[index].rules = rules;
                if self.popups[index].configured && !self.popups[index].done {
                    self.say(who, id, popup::REPOSITIONED, Arguments::new().number(token));
                    self.configure_popup(index);
                }
            }
            _ => return None,
        }
        Some(Ok(()))
    }

    /// Tell it where it is and how large it should be.
    fn configure_popup(&mut self, index: usize) {
        let popup = &self.popups[index];
        let parent = popup.parent.and_then(|parent| {
            let key = (popup.client, parent);
            if let Some(window) = self.index_of(key) {
                return Some(self.windows[window].inside());
            }
            let above = self.popup_of(key)?;
            let (window, (x, y)) = self.root_of(above)?;
            let (left, top) = self.windows[window].inside();
            Some((left + x, top + y))
        });
        let Some((x, y)) = parent else { return };
        let place = popup.rules.place(self.room_for_popups().moved(-x, -y));
        let (who, id, xdg) = (popup.client, popup.id, popup.xdg_surface);
        let serial = self.next_serial();
        self.say(who, id, popup::CONFIGURE, Arguments::new().signed(place.left).signed(place.top).signed(place.width()).signed(place.height()));
        self.say(who, xdg, xdg_surface::CONFIGURE, Arguments::new().number(serial));
        let asked = &mut self.popups[index].asked;
        asked.push((serial, (place.left, place.top)));
        if asked.len() > 100 {
            asked.remove(0);
        }
    }

    /// Between the islands and the dock, which are in front of windows.
    fn room_for_popups(&self) -> Area {
        let room = self.room();
        let islands = self.has_islands();
        let dock = self.dock_at_rest().is_some();
        Area {
            top: if islands { room.top } else { MARGIN },
            bottom: if dock { self.dock_top() - MARGIN } else { room.bottom },
            ..room
        }
    }

    /// `xdg_surface.ack_configure`. False if there was no such thing.
    pub(super) fn popup_acknowledges(&mut self, index: usize, serial: u32) -> bool {
        let popup = &mut self.popups[index];
        let Some(at) = popup.asked.iter().position(|(asked, _)| *asked == serial) else { return false };
        popup.taken = popup.asked.drain(..=at).last().map(|(_, place)| place);
        true
    }

    /// Everything about it is as was said since the last time: its picture
    /// has this size, if there is one, and `drawn` is new.
    pub(super) fn popup_committed(&mut self, index: usize, size: Option<(i32, i32)>, part: Option<Area>, drawn: Area) {
        if self.popups[index].done {
            return;
        }
        let before = self.popups[index].open.then(|| self.popup_area(index)).flatten();
        let popup = &mut self.popups[index];
        let Some(size) = size else {
            if std::mem::take(&mut popup.open) {
                popup.configured = false;
                popup.asked.clear();
                self.change(before.unwrap_or(Area::NONE));
                self.look_again();
            } else if !popup.configured {
                popup.configured = true;
                self.configure_popup(index);
            }
            return;
        };
        let whole = Area::new(0, 0, size.0, size.1);
        let part = part.or((popup.part != Area::NONE).then_some(popup.part)).unwrap_or(whole).within(whole);
        popup.part = if part.is_empty() { whole } else { part };
        popup.size = size;
        popup.at = popup.taken.take().unwrap_or(popup.at);
        let is_new = !std::mem::replace(&mut popup.open, true);
        let (who, surface) = popup.key();
        let Some(now) = self.popup_area(index) else { return };
        if before == Some(now) {
            return self.change(drawn.moved(now.left, now.top).within(now));
        }
        self.change(before.unwrap_or(Area::NONE));
        self.change(now);
        if is_new {
            for screen in self.clients.get(&who).map(|client| client.outputs()).unwrap_or_default() {
                self.say(who, surface, ON_SCREEN, Arguments::new().number(screen));
            }
            self.look_again();
        } else {
            self.look_under_pointer();
        }
    }

    /// Where the pointer is on a popup's surface.
    pub(super) fn place_on_popup(&self, key: (ClientId, u32)) -> Option<(f64, f64)> {
        let area = self.popup_area(self.popup_of(key)?)?;
        Some(((self.pointer.0 - area.left) as f64, (self.pointer.1 - area.top) as f64))
    }
}

impl Window {
    /// The corner of its inside.
    fn inside(&self) -> (i32, i32) {
        (self.x, self.y + self.bar())
    }
}

#[test]
fn stays_on_the_screen() {
    let room = Area { left: 0, top: 0, right: 1000, bottom: 700 };
    // Under a button, as a menu is: from its left bottom corner to the right.
    let menu = |x: i32, y: i32, adjust: u32| Rules { size: (200, 300), beside: Some(Area::new(x, y, 80, 30)), anchor: 6, gravity: 8, adjust, offset: (0, 5) }.place(room);
    let all = |bit: u32| bit | bit << 1;
    assert_eq!(menu(100, 100, 0), Area::new(100, 135, 200, 300));
    assert_eq!(menu(900, 600, 0), Area::new(900, 635, 200, 300));
    // Above it, and to the left of its right end.
    assert_eq!(menu(900, 600, all(FLIP)), Area::new(780, 305, 200, 300));
    // Neither above nor below is there room: as low as it goes.
    assert_eq!(menu(900, 380, all(FLIP | SLIDE)).top, 85);
    assert_eq!(menu(100, 290, 2 * SLIDE).top, 325);
    assert_eq!(menu(950, 600, all(SLIDE)), Area::new(800, 400, 200, 300));
    assert_eq!(menu(900, 600, all(RESIZE)), Area::new(900, 635, 100, 65));
    // In the middle of something, and larger than the screen.
    let large = Rules { size: (3000, 40), beside: Some(Area::new(400, 100, 80, 30)), adjust: SLIDE | RESIZE, ..Rules::default() };
    assert_eq!(large.place(room), Area::new(0, 95, 1000, 40));
    // Off the screen altogether: at least it has a size.
    let far = Rules { beside: Some(Area::new(5000, 100, 1, 1)), adjust: RESIZE, ..large };
    assert!(far.place(room).width() > 0);
}
