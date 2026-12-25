//! What Meridian looks like: see design.md. While it draws, it notes what's
//! where, which is how a press is understood.

use velocity::font::{self, BODY, LARGE, NOTE, TITLE};
use velocity::icon::{self, Icon};
use velocity::parts::{self, Height, State};
use velocity::picture::{Area, Picture, mix};
use velocity::server::look::draw_panel;
use velocity::style::{Palette, ROUND_BUTTON};

use crate::{Action, Answer, EDIT, MENU, Meridian, Over, Press, Which};

const TOOLS: i32 = 48;
const FOOT: i32 = 28;
const FIND: (i32, i32) = (404, 88);
/// How much room there is for what's typed.
pub const FIND_ROOM: i32 = 146;
pub const WITH_ROOM: i32 = 240;

/// Where the text is.
pub fn page_area(window: Area) -> Area {
    Area { top: TOOLS, bottom: (window.bottom - FOOT).max(TOOLS + 60), ..window }
}

/// How it's drawn, for all below.
struct Pen<'a> {
    to: &'a mut Picture,
    palette: Palette,
    hits: Vec<(Area, Press)>,
    mouse: Option<(i32, i32)>,
    pressed: bool,
    whole: Area,
}

impl Pen<'_> {
    fn state(&self, area: Area, chosen: bool) -> State {
        let on = self.mouse.is_some_and(|(x, y)| area.has(x, y));
        State { on, chosen, pressed: on && self.pressed, reached: false }
    }

    fn hit(&mut self, area: Area, press: Press) {
        self.hits.push((area, press));
    }

    fn write(&mut self, x: i32, area: Area, text: &str, style: font::Style, colour: u32) {
        font::write(self.to, x, area.top + (area.height() - style.line) / 2, text, style, colour, area);
    }

    fn icon(&mut self, area: Area, icon: &Icon, chosen: bool, usable: bool, action: Action) {
        let state = self.state(area, chosen);
        parts::icon_button(self.to, area, icon, state, usable, &self.palette, area);
        if usable {
            self.hit(area, Press::Do(action));
        }
    }

    fn button(&mut self, area: Area, words: &str, action: Action) {
        let state = self.state(area, false);
        parts::button(self.to, area, words, state, &self.palette, area);
        self.hit(area, Press::Do(action));
    }
}

/// Draw everything. Where one can press, the topmost last.
pub fn draw(meridian: &mut Meridian, to: &mut Picture) -> Vec<(Area, Press)> {
    let palette = Palette::of(&meridian.settings);
    let whole = to.whole();
    // Under a menu or a question nothing else is reached.
    let covered = !matches!(meridian.over, Over::None | Over::Line(_));
    let mouse = meridian.mouse;
    let mut pen = Pen { to, palette, hits: Vec::new(), mouse: mouse.filter(|_| !covered), pressed: meridian.pressed, whole };
    pen.to.fill(whole, palette.ground);

    let page = page_area(whole);
    pen.hit(page, Press::Page);
    let grip = meridian.page.grip();
    let strong = meridian.pulled == Press::Bar || grip.is_some_and(|grip| pen.state(grip, false).on);
    let keys = meridian.front && !covered && meridian.active().is_none();
    let found = meridian.finding.as_ref().map_or(&[][..], |finding| &finding.found);
    meridian.page.draw(pen.to, found, keys, strong, &palette);
    if meridian.page.text.is_empty() {
        meridian.page.hint(pen.to, "Write something, or open a file with Ctrl O", &palette);
    }
    if let Some(grip) = grip {
        pen.hit(grip, Press::Bar);
    }
    tools(meridian, &mut pen);
    foot(meridian, &mut pen);
    if meridian.finding.is_some() {
        find(meridian, &mut pen);
    }
    if !covered {
        note(meridian, &mut pen);
    }
    pen.mouse = mouse;
    match &mut meridian.over {
        Over::Choose(chooser) => chooser.draw(pen.to, mouse, meridian.pressed, &palette),
        Over::Line(_) => line(meridian, &mut pen),
        Over::Menu { .. } => menu(meridian, &mut pen),
        Over::Ask(..) => ask(meridian, &mut pen),
        Over::None => {}
    }
    pen.hits
}

/// The row above: what it is, where it is, and what's done most.
fn tools(meridian: &Meridian, pen: &mut Pen) {
    let palette = pen.palette;
    let area = Area { bottom: TOOLS, ..pen.whole };
    pen.to.fill(area, palette.ground);
    pen.hit(area, Press::Nothing);
    let (top, text) = (8, &meridian.page.text);
    // (A file that isn't there yet can be saved, even if it's empty.)
    let changed = text.is_changed();
    let ready = changed || meridian.path.is_some() && meridian.stamp.is_none();
    let width = font::width("Save", TITLE) + 32;
    let save = Area::new(area.right - 16 - width, top, width, 32);
    let state = pen.state(save, ready);
    if ready {
        parts::button(pen.to, save, "Save", state, &palette, area);
        pen.hit(save, Press::Do(Action::Save));
    } else {
        draw_panel(pen.to, save, ROUND_BUTTON, palette.sunk, 255, area);
        font::write_in(pen.to, save, "Save", BODY, palette.faint, area);
    }
    let square = |left: i32| Area::new(left, top, 32, 32);
    let menu_open = matches!(meridian.over, Over::Menu { at: None, .. });
    pen.icon(square(save.left - 12 - 32), &icon::LIST, menu_open, true, Action::Menu);
    let finding = meridian.finding.is_some();
    pen.icon(square(save.left - 48 - 32), &icon::SEARCH, finding, true, if finding { Action::CloseFind } else { Action::Find });
    let (line, much) = palette.line;
    draw_panel(pen.to, Area::new(save.left - 89, 14, 1, 20), 0, line, much, area);
    pen.icon(square(save.left - 97 - 32), &icon::REDO, false, text.can_redo(), Action::Redo);
    pen.icon(square(save.left - 133 - 32), &icon::UNDO, false, text.can_undo(), Action::Undo);
    let room = Area { left: 24, right: save.left - 133 - 32 - 16, ..area };
    let name = font::shortened(&meridian.name(), TITLE, room.width());
    pen.write(room.left, room, &name, TITLE, palette.words);
    let left = room.left + font::width(&name, TITLE) + 12;
    // The end of a long way says more than its beginning; that it isn't saved
    // always has to be there.
    let more = if changed { "  ·  changed" } else { "" };
    let wide = room.right - left - font::width(more, NOTE);
    let mut place = meridian.place();
    while font::width(&place, NOTE) > wide {
        match place.trim_start_matches("… / ").split_once(" / ") {
            Some((_, rest)) => place = format!("… / {rest}"),
            None => {
                place = String::new();
                break;
            }
        }
    }
    let words = if place.is_empty() { more.trim_start_matches(['·', ' ']).to_string() } else { place + more };
    pen.write(left, Area { left, ..room }, &words, NOTE, palette.faint);
}

fn foot(meridian: &mut Meridian, pen: &mut Pen) {
    let palette = pen.palette;
    let area = Area { top: page_area(pen.whole).bottom, ..pen.whole };
    pen.to.fill(area, palette.ground);
    pen.hit(area, Press::Nothing);
    let (line, column) = meridian.page.position();
    let (from, to) = meridian.page.text.chosen();
    let mut where_ = format!("Line {line}, column {column}");
    if from != to {
        let count = meridian.page.text.between(from, to).chars().count();
        where_ += &if count == 1 { "  ·  1 letter chosen".to_string() } else { format!("  ·  {count} letters chosen") };
    }
    pen.write(24, area, &where_, NOTE, palette.faint);
    let kind = if meridian.code { "Code" } else { "Text" };
    let kind_area = Area { left: area.right - 24 - font::width(kind, NOTE) - 8, right: area.right - 16, ..area };
    let on = pen.state(kind_area, false).on;
    if on {
        draw_panel(pen.to, Area { top: area.top + 2, bottom: area.bottom - 4, ..kind_area }, 6, palette.sunk, 255, area);
    }
    pen.write(kind_area.left + 8, area, kind, NOTE, if on { palette.words } else { palette.faint });
    pen.hit(kind_area, Press::Do(Action::Kind));
    let length = meridian.length();
    pen.write(kind_area.left - 8 - font::width(&length, NOTE), area, &length, NOTE, palette.faint);
}

fn find(meridian: &Meridian, pen: &mut Pen) {
    let Some(finding) = &meridian.finding else { return };
    let palette = pen.palette;
    let area = Area::new(pen.whole.right - 16 - FIND.0, TOOLS + 4, FIND.0, FIND.1);
    parts::float(pen.to, area, Height::Near, &palette);
    pen.hit(area, Press::Nothing);
    let active = meridian.active();
    let mut fields = Vec::new();
    for (which, field, hint, row) in [(Which::Find, &finding.find, "Find", 0), (Which::With, &finding.with, "Replace with", 1)] {
        let place = Area::new(area.left + 8, area.top + 8 + row * 40, 264, 32);
        if active == Some(which) {
            draw_panel(pen.to, place.grown(1), ROUND_BUTTON + 1, palette.accent, 255, area);
        }
        draw_panel(pen.to, place, ROUND_BUTTON, palette.sunk, 255, area);
        let inner = if which == Which::Find { Area { left: place.left + 36, right: place.left + 36 + FIND_ROOM, ..place } } else { Area { left: place.left + 12, right: place.left + 12 + WITH_ROOM, ..place } };
        // (Without the keys there's no cursor in it.)
        if active == Some(which) {
            field.draw(pen.to, inner, hint, &palette, area);
        } else {
            let (words, colour) = if field.text().is_empty() { (hint, palette.faint) } else { (field.text(), palette.words) };
            pen.write(inner.left, inner, words, BODY, colour);
        }
        pen.hit(place, Press::Field(which, inner));
        fields.push(place);
    }
    icon::draw(pen.to, Area::new(fields[0].left + 12, fields[0].top + 8, 16, 16), &icon::SEARCH, palette.faint, area);
    if !finding.find.text().is_empty() {
        let count = finding.found.len();
        let words = match meridian.current() {
            _ if count == 0 => "none".into(),
            Some(index) => format!("{} of {count}", index + 1),
            None => format!("{count}"),
        };
        pen.write(fields[0].right - 10 - font::width(&words, NOTE), fields[0], &words, NOTE, palette.faint);
    }
    let any = !finding.found.is_empty();
    let square = |index: i32| Area::new(fields[0].right + 8 + index * 36, fields[0].top, 32, 32);
    pen.icon(square(0), &icon::UP, false, any, Action::Previous);
    pen.icon(square(1), &icon::DOWN, false, any, Action::Next);
    pen.icon(square(2), &icon::CLOSE, false, true, Action::CloseFind);
    let one = Area::new(fields[1].right + 8, fields[1].top, font::width("Replace", BODY) + 24, 32);
    pen.button(one, "Replace", Action::Replace);
    pen.button(Area { left: one.right + 4, right: area.right - 8, ..one }, "All", Action::ReplaceAll);
}

fn line(meridian: &Meridian, pen: &mut Pen) {
    let Over::Line(field) = &meridian.over else { return };
    let palette = pen.palette;
    let words = "Go to line";
    let left = font::width(words, BODY) + 28;
    let width = left + 96 + 24 + 8;
    let area = Area::new(pen.whole.right - 16 - width, TOOLS + 4, width, 48);
    parts::float(pen.to, area, Height::Near, &palette);
    pen.hit(area, Press::Nothing);
    pen.write(area.left + 16, area, words, BODY, palette.words);
    let place = Area { left: area.left + left, right: area.right - 8, top: area.top + 8, bottom: area.bottom - 8 };
    draw_panel(pen.to, place.grown(1), ROUND_BUTTON + 1, palette.accent, 255, area);
    draw_panel(pen.to, place, ROUND_BUTTON, palette.sunk, 255, area);
    let inner = Area { left: place.left + 12, right: place.right - 12, ..place };
    field.draw(pen.to, inner, &format!("1 to {}", meridian.page.text.lines().len()), &palette, area);
    pen.hit(place, Press::Field(Which::Line, inner));
}

fn note(meridian: &Meridian, pen: &mut Pen) {
    let Some(note) = &meridian.note else { return };
    let palette = pen.palette;
    let words = font::shortened(&note.text, BODY, pen.whole.width() - 64);
    let width = font::width(&words, BODY) + 32;
    let area = Area::new((pen.whole.width() - width) / 2, page_area(pen.whole).bottom - 56, width, 40);
    parts::float(pen.to, area, Height::Near, &palette);
    pen.hit(area, Press::Nothing);
    pen.write(area.left + 16, area, &words, BODY, if note.bad { palette.danger } else { palette.words });
}

/// How high the lines between groups in a menu are.
const GAP: i32 = 9;

fn menu(meridian: &Meridian, pen: &mut Pen) {
    let Over::Menu { at, reached } = &meridian.over else { return };
    let palette = pen.palette;
    let actions: &[Option<Action>] = if at.is_some() { &EDIT } else { &MENU };
    let height = actions.iter().map(|action| if action.is_some() { 32 } else { GAP }).sum::<i32>() + 16;
    let width = if at.is_some() { 200 } else { 252 };
    // (The large one hangs from its button.)
    let (left, top) = at.unwrap_or((pen.whole.right - 112 - width + 24, TOOLS + 4));
    let area = Area::new(left.min(pen.whole.right - width - 8).max(8), top.min(pen.whole.bottom - height - 8).max(8), width, height);
    pen.hit(pen.whole, Press::Away);
    pen.hit(area, Press::Nothing);
    parts::float(pen.to, area, Height::Near, &palette);
    let look = meridian.page.look();
    let (from, to) = meridian.page.text.chosen();
    let mut top = area.top + 8;
    for (index, action) in actions.iter().enumerate() {
        let Some(action) = *action else {
            let (line, much) = palette.line;
            draw_panel(pen.to, Area::new(area.left + 20, top + 4, width - 40, 1), 0, line, much, area);
            top += GAP;
            continue;
        };
        let row = Area::new(area.left + 8, top, width - 16, 32);
        top += 32;
        let reached = *reached == Some(index);
        let usable = from != to || !matches!(action, Action::Cut | Action::Copy);
        let sized = action == Action::Size;
        let state = State { reached, ..if sized || !usable { State::default() } else { pen.state(row, false) } };
        let colour = if usable { palette.words } else { mix(palette.ground, palette.words, 110) };
        parts::action(pen.to, row, None, action.words(), colour, state, &palette, area);
        if sized {
            let small = Area::new(row.right - 28 - 28 - 32, row.top + 2, 28, 28);
            let large = Area { left: row.right - 28, right: row.right, ..small };
            pen.icon(small, &icon::MINUS, false, look.size > velocity::text::page::SMALLEST, Action::Smaller);
            pen.icon(large, &icon::PLUS, false, look.size < velocity::text::page::LARGEST, Action::Larger);
            font::write_in(pen.to, Area { left: small.right, right: large.left, ..row }, &look.size.to_string(), BODY, palette.words, row);
            continue;
        }
        let set = action == Action::Wrap && look.wrap || action == Action::Numbers && look.numbers;
        if set {
            icon::draw(pen.to, Area::new(row.right - 28, row.top + 8, 16, 16), &icon::DONE, palette.accent, row);
        }
        let keys = action.keys();
        pen.write(row.right - 12 - font::width(keys, NOTE), row, keys, NOTE, palette.faint);
        if usable {
            pen.hit(row, Press::Do(action));
        }
    }
}

fn ask(meridian: &Meridian, pen: &mut Pen) {
    let Over::Ask(question, reached) = &meridian.over else { return };
    let width = 420.min(pen.whole.width() - 16);
    let room = width - 48;
    let (heading, words) = meridian.question(question);
    let area = Area::new((pen.whole.width() - width) / 2, (pen.whole.height() - 156) / 2, width, 156);
    pen.hit(pen.whole, Press::Nothing);
    parts::float(pen.to, area, Height::Far, &pen.palette);
    let palette = Palette { ground: pen.palette.floating(), ..pen.palette };
    font::write(pen.to, area.left + 24, area.top + 24, &font::shortened(&heading, LARGE, room), LARGE, palette.words, area);
    font::write(pen.to, area.left + 24, area.top + 56, &font::shortened(&words, BODY, room), BODY, palette.faint, area);
    let mut right = area.right - 24;
    for (index, &(answer, words)) in question.answers().iter().enumerate().rev() {
        let width = font::width(words, TITLE) + 32;
        // What loses something is away from the others.
        let place = if answer == Answer::Lose { Area::new(area.left + 24, area.bottom - 56, width, 32) } else { Area::new(right - width, area.bottom - 56, width, 32) };
        right = place.left - 8;
        let state = State { reached: index == *reached && meridian.by_keys, ..pen.state(place, answer == Answer::Main) };
        let palette = if answer == Answer::Lose { Palette { words: palette.danger, ..palette } } else { palette };
        parts::button(pen.to, place, words, state, &palette, area);
        pen.hit(place, Press::Answer(index));
    }
}
