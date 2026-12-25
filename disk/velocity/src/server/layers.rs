//! Surfaces inside of others (`wl_subsurface`): a program can put parts of a
//! window, like a field to search in, on surfaces of their own.
//!
//! What a window or a menu shows is put together here to one picture, so that
//! everything else (frames, round corners, what's drawn again) needs to know
//! about one only. What reaches out of the surface that they're in the end
//! part of isn't shown.

use std::collections::HashMap;
use std::rc::Rc;

use super::requests::{Buffer, Client, Content, Fault, Object, Surface, fault, take_picture};
use super::{ClientId, Desktop};
use crate::picture::{Area, Picture};
use crate::protocol::*;
use crate::wire::{Arguments, Reader};

/// How far one can be inside of another, and how many a program may have.
const DEEPEST: usize = 50;
const MOST_LAYERS: usize = 1000;
/// Farther out they needn't be. (So that sums stay small.)
const FARTHEST: i32 = 1 << 15;
/// Larger than any surface: it has to be put together anew.
const EVERYTHING: Area = Area { left: -(1 << 29), top: -(1 << 29), right: 1 << 29, bottom: 1 << 29 };

/// What's to be from the next `commit` on, or was said by then.
#[derive(Default)]
pub struct Next {
    /// Some(None) is nothing.
    pub picture: Option<Option<(u32, Rc<Buffer>)>>,
    pub changed: Area,
    pub callbacks: Vec<u32>,
    pub part: Option<Area>,
    pub input: Option<Option<Vec<(bool, Area)>>>,
    order: Option<Vec<Place>>,
}

/// Where a surface is in the one that it's part of.
#[derive(Clone, Copy, PartialEq)]
pub struct Place {
    surface: u32,
    x: i32,
    y: i32,
}

/// What makes a surface part of another.
pub struct Role {
    /// Its `wl_subsurface`.
    id: u32,
    /// None if that has gone.
    parent: Option<u32>,
    /// It changes together with its parent only.
    together: bool,
}

/// What a surface has to do with others.
#[derive(Default)]
pub struct Layers {
    role: Option<Role>,
    /// Those in it, from behind to the front, and itself among them. Empty if
    /// there are none.
    order: Vec<Place>,
    /// What it said, but which waits for its parent. (If that's nothing new,
    /// those in it may still have waited for it.)
    kept: Option<Next>,
    /// Itself and those in it, put together, if there are any.
    whole: Option<Picture>,
}

impl Layers {
    pub fn is_part(&self) -> bool {
        self.role.is_some()
    }
}

impl Next {
    /// Have `later` on top of it. A picture that's never going to be used now
    /// is given back.
    fn add(&mut self, later: Next) -> Option<(u32, Rc<Buffer>)> {
        let mut unused = None;
        if let Some(picture) = later.picture {
            unused = self.picture.replace(picture).flatten();
        }
        self.changed = self.changed.with(later.changed);
        self.callbacks.extend(later.callbacks);
        self.part = later.part.or(self.part);
        self.input = later.input.or(self.input.take());
        self.order = later.order.or(self.order.take());
        unused
    }
}

impl Surface {
    /// What it looks like, with those in it, and whether one can see through.
    pub fn looks(&self) -> Option<(&Picture, bool)> {
        let content = self.content.as_ref()?;
        Some((self.layers.whole.as_ref().unwrap_or(&content.picture), content.clear))
    }
}

type Surfaces = HashMap<u32, Surface>;

/// Those in surface `id`, from behind to the front, itself among them.
fn order_of(surfaces: &Surfaces, id: u32) -> Vec<Place> {
    match surfaces.get(&id) {
        Some(surface) if !surface.layers.order.is_empty() => surface.layers.order.clone(),
        _ => vec![Place { surface: id, x: 0, y: 0 }],
    }
}

/// Draw it, and those in it, with its corner at (`x`, `y`).
fn draw(surfaces: &Surfaces, id: u32, (x, y): (i32, i32), to: &mut Picture, clip: Area) {
    let Some(content) = surfaces.get(&id).and_then(|surface| surface.content.as_ref()) else { return };
    for place in order_of(surfaces, id) {
        if place.surface != id {
            draw(surfaces, place.surface, (x + place.x, y + place.y), to, clip);
            continue;
        }
        let there = content.picture.whole().moved(x, y).within(clip);
        for row in there.top..there.bottom {
            let from = &content.picture.line((row - y) as usize)[(there.left - x) as usize..];
            for (to, &pixel) in to.line_mut(row as usize)[there.left as usize..there.right as usize].iter_mut().zip(from) {
                *to = if content.clear { over(*to, pixel) } else { pixel | 0xFF << 24 };
            }
        }
    }
}

/// A pixel in front of another, where one may still see through both.
fn over(behind: u32, pixel: u32) -> u32 {
    let through = 255 - (pixel >> 24);
    let part = |shift: u32| ((pixel >> shift & 0xFF) + (behind >> shift & 0xFF) * through / 255).min(255) << shift;
    part(24) | part(16) | part(8) | part(0)
}

/// Which one of it, and those in it, wants the mouse at (`x`, `y`).
fn at(surfaces: &Surfaces, id: u32, x: i32, y: i32) -> Option<u32> {
    let surface = surfaces.get(&id)?;
    let content = surface.content.as_ref()?;
    order_of(surfaces, id).into_iter().rev().find_map(|place| match place.surface == id {
        true => (content.picture.whole().has(x, y) && surface.takes_mouse(x, y).unwrap_or(true)).then_some(id),
        false => at(surfaces, place.surface, x - place.x, y - place.y),
    })
}

/// Those in it that have something to show.
fn add_shown(surfaces: &Surfaces, id: u32, to: &mut Vec<u32>) {
    let Some(surface) = surfaces.get(&id).filter(|surface| surface.content.is_some()) else { return };
    for place in surface.layers.order.iter().filter(|place| place.surface != id) {
        if surfaces.get(&place.surface).is_some_and(|inner| inner.content.is_some()) {
            to.push(place.surface);
            add_shown(surfaces, place.surface, to);
        }
    }
}

impl Client {
    fn parent(&self, id: u32) -> Option<u32> {
        self.surfaces.get(&id)?.layers.role.as_ref()?.parent
    }

    /// The surface that it's in the end part of, and where in that it is. None
    /// if it isn't anywhere yet.
    fn root(&self, id: u32) -> Option<(u32, (i32, i32))> {
        let (mut id, mut x, mut y) = (id, 0, 0);
        while self.surfaces.get(&id)?.layers.is_part() {
            let parent = self.parent(id)?;
            let place = self.surfaces.get(&parent)?.layers.order.iter().find(|place| place.surface == id)?;
            (id, x, y) = (parent, x + place.x, y + place.y);
        }
        Some((id, (x, y)))
    }

    /// It, or one that it's in, changes only with its parent.
    fn waits(&self, id: u32) -> bool {
        let mut next = Some(id);
        while let Some(id) = next {
            next = self.parent(id);
            if next.is_some() && self.surfaces.get(&id).and_then(|surface| surface.layers.role.as_ref()).is_some_and(|role| role.together) {
                return true;
            }
        }
        false
    }

    /// The program can have this buffer back, if it's still there.
    fn give_back(&mut self, (number, buffer): (u32, Rc<Buffer>)) {
        // (Its number may be another's by now.)
        if matches!(self.object(number), Some(Object::Buffer(now)) if Rc::ptr_eq(now, &buffer)) {
            self.wire.say(number, buffer::RELEASE, Arguments::new());
        }
    }

    /// If it's to wait for its parent, keep what it said. False if not.
    pub(super) fn keep(&mut self, id: u32) -> bool {
        if !self.waits(id) {
            return false;
        }
        if let Some(surface) = self.surfaces.get_mut(&id) {
            let next = std::mem::take(&mut surface.next);
            if let Some(unused) = surface.layers.kept.get_or_insert_default().add(next) {
                self.give_back(unused);
            }
        }
        true
    }

    /// From now on it's as `next` says, and so are those in it that waited.
    /// What has to be drawn again.
    pub(super) fn apply(&mut self, id: u32, next: Next) -> Result<Area, Fault> {
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(Area::NONE) };
        if let Some(input) = next.input {
            surface.input = input;
        }
        surface.callbacks.extend(next.callbacks);
        let size = |content: &Option<Content>| content.as_ref().map(|content| (content.picture.width, content.picture.height));
        let before = size(&surface.content);
        let mut drawn = Area::NONE;
        match next.picture {
            Some(Some((number, buffer))) => {
                let result = take_picture(&mut surface.content, &buffer, next.changed);
                // It has been copied: the program can have it back.
                self.give_back((number, buffer));
                match result {
                    Ok(area) => drawn = area,
                    Err(why) => return fault(DISPLAY, display::NO_MEMORY, &why),
                }
            }
            Some(None) => surface.content = None,
            None => {}
        }
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(drawn) };
        let now = size(&surface.content);
        if now != before {
            drawn = EVERYTHING;
        }
        if let Some(order) = next.order.filter(|order| *order != surface.layers.order) {
            surface.layers.order = order;
            drawn = EVERYTHING;
        }
        if before.is_none() && now.is_some() && surface.layers.is_part() {
            for screen in self.outputs() {
                self.wire.say(id, surface::ENTER, Arguments::new().number(screen));
            }
        }
        for place in self.surfaces.get(&id).map(|surface| surface.layers.order.clone()).unwrap_or_default() {
            let Some(inner) = self.surfaces.get_mut(&place.surface).filter(|_| place.surface != id) else { continue };
            if let Some(kept) = inner.layers.kept.take() {
                drawn = drawn.with(self.apply(place.surface, kept)?.moved(place.x, place.y));
            }
        }
        Ok(drawn)
    }

    /// It doesn't wait any more, and neither do those in it that only did
    /// because of it. What has to be drawn again.
    fn stop_waiting(&mut self, id: u32) -> Result<Area, Fault> {
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(Area::NONE) };
        let mut drawn = match surface.layers.kept.take() {
            Some(kept) => self.apply(id, kept)?,
            None => Area::NONE,
        };
        for place in self.surfaces.get(&id).map(|surface| surface.layers.order.clone()).unwrap_or_default() {
            let alone = self.surfaces.get(&place.surface).and_then(|inner| inner.layers.role.as_ref()).is_some_and(|role| !role.together);
            if alone && place.surface != id {
                drawn = drawn.with(self.stop_waiting(place.surface)?.moved(place.x, place.y));
            }
        }
        Ok(drawn)
    }

    /// Put surface `id` and those in it together again, where it changed.
    pub(super) fn put_together(&mut self, id: u32, changed: Area) {
        let Some(surface) = self.surfaces.get_mut(&id) else { return };
        let before = surface.layers.whole.take();
        let Some(content) = surface.content.as_ref().filter(|_| surface.layers.order.len() > 1) else { return };
        let (width, height) = (content.picture.width, content.picture.height);
        let (mut whole, changed) = match before.filter(|before| (before.width, before.height) == (width, height)) {
            Some(before) => (before, changed),
            None => (Picture::new(width, height), EVERYTHING),
        };
        let changed = changed.within(whole.whole());
        whole.fill(changed, 0);
        draw(&self.surfaces, id, (0, 0), &mut whole, changed);
        if let Some(surface) = self.surfaces.get_mut(&id) {
            surface.layers.whole = Some(whole);
        }
    }

    /// Those that show with surface `id`, without itself.
    pub(super) fn shown_in(&self, id: u32) -> Vec<u32> {
        let mut found = Vec::new();
        add_shown(&self.surfaces, id, &mut found);
        found
    }

    /// Change the order of those in `parent`, from its next `commit` on.
    fn reorder(&mut self, parent: u32, change: impl FnOnce(&mut Vec<Place>)) {
        let Some(surface) = self.surfaces.get_mut(&parent) else { return };
        let latest = surface.next.order.take().or_else(|| surface.layers.kept.as_ref()?.order.clone()).unwrap_or_else(|| surface.layers.order.clone());
        let mut order = if latest.is_empty() { vec![Place { surface: parent, x: 0, y: 0 }] } else { latest };
        change(&mut order);
        surface.next.order = Some(order);
    }
}

impl Desktop {
    pub(super) fn on_layers(&mut self, who: ClientId, id: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let client = self.clients.get_mut(&who)?;
        if code == subcompositor::DESTROY {
            client.remove(id);
            return Some(Ok(()));
        }
        if code != subcompositor::GET_SUBSURFACE {
            return None;
        }
        let (new, number, parent) = (arguments.number()?, arguments.number()?, arguments.number()?);
        let Some(surface) = client.surfaces.get(&number).filter(|_| client.surfaces.contains_key(&parent)) else {
            return Some(fault(DISPLAY, display::INVALID_OBJECT, "that's no surface"));
        };
        if !surface.is_free() {
            return Some(fault(id, subcompositor::BAD_SURFACE, "that surface is something already"));
        }
        let above = |id: u32| std::iter::successors(Some(id), |&id| client.parent(id));
        if above(parent).any(|other| other == number) {
            return Some(fault(id, subcompositor::BAD_PARENT, "a surface can't be inside of itself"));
        }
        let parts: Vec<u32> = client.surfaces.iter().filter(|(_, surface)| surface.layers.is_part()).map(|(id, _)| *id).collect();
        // How far the deepest of those in it is down from it.
        let below = parts.iter().filter_map(|&part| above(part).position(|other| other == number)).max().unwrap_or(0);
        if parts.len() >= MOST_LAYERS || above(parent).count() + below >= DEEPEST {
            return Some(fault(DISPLAY, display::NO_MEMORY, "too many surfaces inside of others"));
        }
        if let Err(fault) = client.add(new, Object::Layer(number), 1) {
            return Some(Err(fault));
        }
        if let Some(surface) = client.surfaces.get_mut(&number) {
            surface.layers.role = Some(Role { id: new, parent: Some(parent), together: true });
        }
        client.reorder(parent, |order| order.push(Place { surface: number, x: 0, y: 0 }));
        Some(Ok(()))
    }

    /// About `wl_subsurface` `id`, which makes surface `number` part of
    /// another.
    pub(super) fn on_layer(&mut self, who: ClientId, id: u32, number: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let client = self.clients.get_mut(&who)?;
        // (Its surface may be gone, and the number another's.)
        let role = client.surfaces.get_mut(&number).and_then(|surface| surface.layers.role.as_mut()).filter(|role| role.id == id);
        let parent = role.as_ref().and_then(|role| role.parent);
        let is_there = role.is_some();
        match code {
            subsurface::DESTROY => {
                client.remove(id);
                if is_there {
                    self.take_out(who, number);
                }
            }
            subsurface::SET_POSITION => {
                let (x, y) = (arguments.signed()?.clamp(-FARTHEST, FARTHEST), arguments.signed()?.clamp(-FARTHEST, FARTHEST));
                if let Some(parent) = parent {
                    client.reorder(parent, |order| order.iter_mut().filter(|place| place.surface == number).for_each(|place| (place.x, place.y) = (x, y)));
                }
            }
            subsurface::PLACE_ABOVE | subsurface::PLACE_BELOW => {
                let beside = arguments.number()?;
                let Some(parent) = parent else { return Some(Ok(())) };
                if beside == number || beside != parent && client.parent(beside) != Some(parent) {
                    return Some(fault(id, subsurface::BAD_SURFACE, "that surface isn't beside it"));
                }
                client.reorder(parent, |order| {
                    let Some(from) = order.iter().position(|place| place.surface == number) else { return };
                    let place = order.remove(from);
                    let to = order.iter().position(|place| place.surface == beside).unwrap_or(0);
                    order.insert(to + (code == subsurface::PLACE_ABOVE) as usize, place);
                });
            }
            subsurface::SET_SYNC | subsurface::SET_DESYNC => {
                if let Some(role) = role {
                    role.together = code == subsurface::SET_SYNC;
                }
                if is_there && !client.waits(number) {
                    let changed = match client.stop_waiting(number) {
                        Ok(changed) => changed,
                        Err(fault) => return Some(Err(fault)),
                    };
                    self.layer_changed(who, number, changed);
                }
            }
            _ => return None,
        }
        Some(Ok(()))
    }

    /// Surface `number` isn't part of another any more.
    fn take_out(&mut self, who: ClientId, number: u32) {
        let Some(client) = self.clients.get_mut(&who) else { return };
        let Some(surface) = client.surfaces.get_mut(&number) else { return };
        let Some(role) = surface.layers.role.take() else { return };
        surface.content = None;
        if let Some(unused) = surface.layers.kept.take().and_then(|kept| kept.picture.flatten()) {
            client.give_back(unused);
        }
        let Some(parent) = role.parent else { return };
        if let Some(surface) = client.surfaces.get_mut(&parent) {
            let orders = [Some(&mut surface.layers.order), surface.layers.kept.as_mut().and_then(|kept| kept.order.as_mut()), surface.next.order.as_mut()];
            orders.into_iter().flatten().for_each(|order| order.retain(|place| place.surface != number));
        }
        self.forget_surface((who, number));
        self.layer_changed(who, parent, EVERYTHING);
    }

    /// Surface `number` is about to go.
    pub(super) fn remove_layers(&mut self, who: ClientId, number: u32) {
        self.take_out(who, number);
        let Some(client) = self.clients.get_mut(&who) else { return };
        for role in client.surfaces.values_mut().filter_map(|surface| surface.layers.role.as_mut()) {
            role.parent = role.parent.filter(|parent| *parent != number);
        }
    }

    /// `changed` of surface `number` is different now: have that seen, if
    /// it's part of something that's on the screen.
    pub(super) fn layer_changed(&mut self, who: ClientId, number: u32, changed: Area) {
        if changed.is_empty() {
            return self.look_under_pointer(); // It may want the mouse elsewhere.
        }
        let Some(client) = self.clients.get_mut(&who) else { return };
        let Some((root, (x, y))) = client.root(number) else { return };
        let changed = changed.moved(x, y);
        client.put_together(root, changed);
        if let Some((area, (left, top))) = self.shown_at((who, root)) {
            self.change(changed.moved(left, top).within(area));
        }
        self.look_under_pointer();
    }

    /// Which of the surfaces in `key`, itself among them, the pointer is on.
    pub(super) fn layer_under_pointer(&self, key: (ClientId, u32)) -> (ClientId, u32) {
        let found = self.clients.get(&key.0).filter(|client| client.surfaces.get(&key.1).is_some_and(|surface| !surface.layers.order.is_empty()));
        let inner = found.zip(self.shown_at(key)).and_then(|(client, (_, (left, top)))| at(&client.surfaces, key.1, self.pointer.0 - left, self.pointer.1 - top));
        (key.0, inner.unwrap_or(key.1))
    }

    /// The window's or menu's surface that `key` is in the end part of, and
    /// where in that it is.
    pub(super) fn root_layer(&self, key: (ClientId, u32)) -> Option<((ClientId, u32), (i32, i32))> {
        let (root, at) = self.clients.get(&key.0)?.root(key.1)?;
        Some(((key.0, root), at))
    }
}

#[test]
fn puts_together() {
    assert_eq!(over(0, 0x8040_2010), 0x8040_2010);
    assert_eq!(over(0xFF00_00FF, 0xFF12_3456), 0xFF12_3456);
    assert_eq!(over(0xFFFF_FFFF, 0x8000_0000) >> 24, 255);
    let mut surfaces = Surfaces::new();
    let mut add = |id: u32, size: usize, colour: u32, clear: bool, order: &[(u32, i32, i32)]| {
        let mut picture = Picture::new(size, size);
        picture.fill(picture.whole(), colour);
        let order = order.iter().map(|&(surface, x, y)| Place { surface, x, y }).collect();
        let mut surface = Surface::default();
        (surface.content, surface.layers.order) = (Some(Content { picture, clear }), order);
        surfaces.insert(id, surface);
    };
    // 3 behind, then 1 itself, then 2 with 4 in it.
    add(1, 10, 0, true, &[(3, 0, 0), (1, 0, 0), (2, 5, 5)]);
    add(2, 3, 0x22_2222, false, &[(2, 0, 0), (4, -1, 1)]);
    add(3, 4, 0x33_3333, false, &[]);
    add(4, 2, 0x44_4444, false, &[]);
    let mut whole = Picture::new(10, 10);
    let area = whole.whole();
    draw(&surfaces, 1, (0, 0), &mut whole, area);
    let colour = |x: usize, y: usize| whole.line(y)[x];
    assert_eq!([colour(0, 0), colour(9, 9), colour(5, 5), colour(4, 6), colour(5, 6)], [0xFF33_3333, 0, 0xFF22_2222, 0xFF44_4444, 0xFF44_4444]);
    assert_eq!([at(&surfaces, 1, 4, 6), at(&surfaces, 1, 5, 5), at(&surfaces, 1, 0, 0), at(&surfaces, 1, 20, 0)], [Some(4), Some(2), Some(1), None]);
    let mut shown = Vec::new();
    add_shown(&surfaces, 1, &mut shown);
    assert_eq!(shown, [3, 2, 4]);
}
