//! What floats over the windows and belongs to the desktop itself: the two
//! islands at the top, the dock at the bottom, the menu, and the panel for
//! turning off.
//!
//! What they show is worked out anew before each picture, in `Seen`, and drawn
//! again if it isn't as it was. So nothing else has to know what's on them.

use super::dock::{self, Dock, Hint};
use super::islands::{Islands, SeenPower};
use super::look;
use super::menu::SeenMenu;
use super::windows::Mode;
use super::Desktop;
use crate::icon::Sign;
use crate::parts;
use crate::picture::{Area, Picture};
use crate::settings::Settings;
use crate::style::Palette;

/// Between them, and from them to the edges of the screen.
pub const MARGIN: i32 = 8;

/// What the desktop asks of who runs it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Wish {
    /// A program, and what it's told.
    Start(Vec<String>),
    Terminal,
    Leave,
    Restart,
    TurnOff,
}

/// What ends everything that's open: its name, its icon, and the wish. It has
/// to be chosen twice.
const FINAL: [(&str, &str, Wish); 3] = [("Turn off", "power", Wish::TurnOff), ("Restart", "restart", Wish::Restart), ("Leave the desktop", "leave", Wish::Leave)];
pub(super) const ONCE_MORE: &str = "Once more?";

/// Something that can be chosen in the menu, or to turn off.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Item {
    pub name: String,
    pub sign: Sign,
    pub wish: Wish,
}

impl Item {
    /// What's lost by it can't be got back.
    pub fn is_final(&self) -> bool {
        matches!(self.wish, Wish::Leave | Wish::Restart | Wish::TurnOff)
    }

    pub fn finals() -> impl Iterator<Item = Item> {
        FINAL.into_iter().map(|(name, icon, wish)| Item { name: name.to_string(), sign: Sign { icon: icon.to_string(), name: name.to_string() }, wish })
    }
}

/// All that can be seen of them.
#[derive(Clone, PartialEq, Eq, Default)]
pub(super) struct Seen {
    settings: Settings,
    pub islands: Option<Islands>,
    pub dock: Option<Dock>,
    pub hint: Option<Hint>,
    pub menu: Option<SeenMenu>,
    pub power: Option<SeenPower>,
}

impl Seen {
    /// Where one can see through, blurred: that's drawn as a whole or not at
    /// all.
    fn glass(&self) -> Vec<Area> {
        let mut all = Vec::new();
        all.extend(self.dock.as_ref().map(|dock| dock.area));
        all.extend(self.islands.iter().flat_map(|islands| [islands.long, islands.short]));
        all.extend(self.hint.as_ref().map(|hint| hint.area));
        all.extend(self.menu.as_ref().map(|menu| menu.area));
        all.extend(self.power.as_ref().map(|power| power.area));
        all
    }
}

impl Desktop {
    /// The part of the screen that a window fills.
    pub(super) fn room(&self) -> Area {
        let top = (MARGIN + super::islands::HEIGHT + MARGIN).min(self.height / 2);
        Area { left: MARGIN, top, right: self.width - MARGIN, bottom: self.height - MARGIN }
    }

    /// Where the dock begins, when it's there.
    pub(super) fn dock_top(&self) -> i32 {
        self.height - MARGIN - dock::height(&self.settings)
    }

    /// A window that has the whole screen has the islands' place too.
    pub(super) fn has_islands(&self) -> bool {
        self.menu.is_some() || self.front().is_none_or(|index| self.windows[index].mode != Mode::Fullscreen)
    }

    /// See what's to be shown now, and have it drawn if that's something else
    /// than before.
    pub(super) fn look_at_panels(&mut self) {
        if self.move_dock() {
            self.look_under_pointer();
        }
        let mut now = Seen {
            settings: self.settings,
            islands: self.has_islands().then(|| self.islands()),
            dock: self.dock(),
            hint: None,
            menu: self.seen_menu(),
            power: self.seen_power(),
        };
        now.hint = now.dock.as_ref().filter(|_| now.menu.is_none()).and_then(|dock| dock.hint(self.width));
        if now == self.seen {
            return;
        }
        let before = std::mem::replace(&mut self.seen, now);
        let now = &self.seen;
        let all = before.settings != now.settings;
        let mut changed = Vec::new();
        let mut compare = |same: bool, areas: [Option<Area>; 2]| {
            if all || !same {
                changed.extend(areas.into_iter().flatten().map(look::reach));
            }
        };
        let islands = [&before, now].map(|seen| seen.islands.as_ref());
        compare(islands[0].map(Islands::on_long) == islands[1].map(Islands::on_long), islands.map(|islands| islands.map(|islands| islands.long)));
        compare(islands[0].map(Islands::on_short) == islands[1].map(Islands::on_short), islands.map(|islands| islands.map(|islands| islands.short)));
        compare(before.dock == now.dock, [&before, now].map(|seen| seen.dock.as_ref().map(|dock| dock.area)));
        compare(before.hint == now.hint, [&before, now].map(|seen| seen.hint.as_ref().map(|hint| hint.area)));
        compare(before.menu == now.menu, [&before, now].map(|seen| seen.menu.as_ref().map(|menu| menu.area)));
        compare(before.power == now.power, [&before, now].map(|seen| seen.power.as_ref().map(|power| power.area)));
        changed.into_iter().for_each(|area| self.change(area));
    }

    /// Whether one of them is there, in front of any window.
    pub(super) fn is_on_panel(&self, x: i32, y: i32) -> bool {
        self.has_islands() && self.islands().has(x, y)
            || self.dock_at_rest().is_some_and(|dock| dock.has(x, y))
            || self.seen_menu().is_some_and(|menu| menu.area.has(x, y))
            || self.seen_power().is_some_and(|power| power.area.has(x, y))
    }

    /// The menu and the panel go away.
    pub(super) fn close_panels(&mut self) {
        if self.menu.take().is_some() | self.power.take().is_some() {
            self.look_under_pointer();
        }
    }

    /// The pointer moved, on the menu or the panel perhaps.
    pub(super) fn point_at_panels(&mut self) {
        self.point_at_menu();
        self.point_at_power();
    }

    /// Button `code` goes down on one of them. False if it was elsewhere.
    pub(super) fn press_panel(&mut self, code: u32) -> bool {
        let there = self.press_menu(code) || self.press_power(code) || self.press_islands(code) || self.press_dock(code);
        if !there {
            self.close_panels();
        }
        there
    }

    /// A key goes down while the menu or the panel is open: nobody else gets
    /// it. False if neither is.
    pub(super) fn key_for_panels(&mut self, code: u32) -> bool {
        if self.menu.is_some() {
            self.key_for_menu(code);
        } else if self.power.is_some() {
            self.key_for_power(code);
        } else {
            return false;
        }
        true
    }

    /// What's changed behind glass changes all of the glass: see `Seen::glass`.
    pub(super) fn change_glass(&mut self) {
        let glass: Vec<Area> = self.seen.glass().into_iter().map(|area| area.within(self.whole())).collect();
        // (What's added may touch another.)
        while let Some(&more) = glass.iter().find(|glass| {
            self.changed.iter().any(|area| {
                let both = area.within(**glass);
                !both.is_empty() && both != **glass
            })
        }) {
            self.change(more);
        }
    }

    pub(super) fn draw_panels(&mut self, clip: Area) {
        self.seen.draw(&mut self.shown, clip);
    }
}

impl Seen {
    fn draw(&self, to: &mut Picture, clip: Area) {
        let much = self.settings.solid as u32 * 255 / 100;
        let palette = Palette::of(&self.settings).on_glass(much);
        // (Something small that was changed is never in it: `change_glass`.)
        let mut glass = |area: Area, shadow: f32, inside: &dyn Fn(&mut Picture, Area)| {
            if look::reach(area).within(clip).is_empty() {
                return;
            }
            parts::glass(to, area, much, shadow, &palette, clip);
            let clip = clip.within(area);
            if !clip.is_empty() {
                inside(to, clip);
            }
        };
        const LOW: f32 = 45.0;
        const HIGH: f32 = 90.0;
        if let Some(dock) = &self.dock {
            glass(dock.area, LOW, &|to, clip| dock.draw(to, &palette, clip));
        }
        if let Some(islands) = &self.islands {
            glass(islands.long, LOW, &|to, clip| islands.draw_long(to, &palette, clip));
            glass(islands.short, LOW, &|to, clip| islands.draw_short(to, &palette, clip));
        }
        if let Some(hint) = &self.hint {
            glass(hint.area, LOW, &|to, clip| hint.draw(to, &palette, clip));
        }
        if let Some(menu) = &self.menu {
            glass(menu.area, HIGH, &|to, clip| menu.draw(to, &palette, clip));
        }
        if let Some(power) = &self.power {
            glass(power.area, HIGH, &|to, clip| power.draw(to, &palette, clip));
        }
    }
}

