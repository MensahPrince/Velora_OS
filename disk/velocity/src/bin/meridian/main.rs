//! meridian [FILE]: the text editor. What's written is a `velocity::text`;
//! `draw` says how the window looks; here is what's done with files, and what
//! the mouse and the keys do. Each file has a window, and so a process, of its
//! own.

mod draw;

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

use velocity::chooser::{Chooser, Said};
use velocity::client::{self, Event, Window};
use velocity::devices::{LEFT_BUTTON, RIGHT_BUTTON};
use velocity::field::{Did, Field};
use velocity::files::{self, is_there, shown, why};
use velocity::picture::Area;
use velocity::settings::{self, Settings};
use velocity::terminal::keys::{ALT, CONTROL, SHIFT, character};
use velocity::text::file::{self, Form, Stamp};
use velocity::text::kept::{Keeper, Kept};
use velocity::text::page::{LARGEST, Look, Page, SMALLEST};
use velocity::text::{Found, Place, Text};
use velocity::{clock, sys};

const WIDTH: usize = 880;
const HEIGHT: usize = 606;
const LEAST: (i32, i32) = (480, 320);
const DOUBLE: Duration = Duration::from_millis(400);
/// How long a note stays.
const NOTE: Duration = Duration::from_secs(8);
/// A copy of what isn't saved is made when nothing is typed for a moment, or
/// after a while if it always is.
const QUIET: Duration = Duration::from_millis(1500);
const LONG: Duration = Duration::from_secs(10);
/// Words are counted only in texts that aren't longer than so many lines.
const COUNTED: usize = 20_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    New,
    Open,
    Save,
    SaveAs,
    Undo,
    Redo,
    Find,
    Menu,
    Line,
    Wrap,
    Numbers,
    Size,
    Smaller,
    Larger,
    Kind,
    Cut,
    Copy,
    Paste,
    All,
    Previous,
    Next,
    CloseFind,
    Replace,
    ReplaceAll,
}

/// The menu, and the one that the other mouse button opens. (Without an action
/// it's a line.)
const MENU: [Option<Action>; 9] = [
    Some(Action::New),
    Some(Action::Open),
    Some(Action::SaveAs),
    None,
    Some(Action::Line),
    None,
    Some(Action::Wrap),
    Some(Action::Numbers),
    Some(Action::Size),
];
const EDIT: [Option<Action>; 5] = [Some(Action::Cut), Some(Action::Copy), Some(Action::Paste), None, Some(Action::All)];

impl Action {
    fn words(self) -> &'static str {
        match self {
            Action::New => "New window",
            Action::Open => "Open…",
            Action::SaveAs => "Save as…",
            Action::Line => "Go to line…",
            Action::Wrap => "Wrap long lines",
            Action::Numbers => "Line numbers",
            Action::Size => "Text size",
            Action::Cut => "Cut",
            Action::Copy => "Copy",
            Action::Paste => "Paste",
            Action::All => "Select all",
            _ => "",
        }
    }

    fn keys(self) -> &'static str {
        match self {
            Action::New => "Ctrl N",
            Action::Open => "Ctrl O",
            Action::SaveAs => "Ctrl Shift S",
            Action::Line => "Ctrl G",
            Action::Cut => "Ctrl X",
            Action::Copy => "Ctrl C",
            Action::Paste => "Ctrl V",
            Action::All => "Ctrl A",
            _ => "",
        }
    }
}

/// What a press does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Press {
    Nothing,
    Page,
    Bar,
    Do(Action),
    /// A field, and where its text is.
    Field(Which, Area),
    Answer(usize),
    /// Beside the menu.
    Away,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    Find,
    With,
    Line,
}

/// What has to be answered first.
enum Question {
    /// The window is to be closed, but not everything is saved.
    Closing,
    /// There's text from the last time that was never saved.
    Kept(Kept),
    /// Something of that name is there already.
    Taken(PathBuf, Box<Chooser>),
    /// Another program has changed the file.
    Elsewhere,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Answer {
    /// To lose something; to leave things as they are; and what's usual.
    Lose,
    Cancel,
    Main,
}

impl Question {
    /// Its answers, from the left. The one that's usual is what Enter gives,
    /// unless something would be lost by it.
    fn answers(&self) -> &'static [(Answer, &'static str)] {
        match self {
            Question::Closing => &[(Answer::Lose, "Don’t save"), (Answer::Cancel, "Cancel"), (Answer::Main, "Save")],
            Question::Kept(_) => &[(Answer::Lose, "Throw it away"), (Answer::Cancel, "Not now"), (Answer::Main, "Use it")],
            Question::Taken(..) => &[(Answer::Cancel, "Cancel"), (Answer::Main, "Replace")],
            Question::Elsewhere => &[(Answer::Cancel, "Cancel"), (Answer::Main, "Save anyway")],
        }
    }

    fn usual(&self) -> usize {
        if let Question::Taken(..) | Question::Elsewhere = self { 0 } else { 2 }
    }
}

/// What's over the text, and has the keys.
enum Over {
    None,
    Menu { at: Option<(i32, i32)>, reached: Option<usize> },
    Line(Field),
    Choose(Box<Chooser>),
    /// And the answer that Enter gives.
    Ask(Question, usize),
}

/// The panel for finding.
struct Finding {
    find: Field,
    with: Field,
    /// The field that has the keys. None if the text has them.
    keys: Option<Which>,
    /// Where one began to look.
    from: Place,
    found: Vec<Found>,
    /// The text's version that it was found in.
    version: u64,
}

struct Note {
    text: String,
    bad: bool,
    until: Instant,
}

/// What's to be done with the window.
enum Want {
    Copy(String),
    Paste,
    Title,
    Close,
}

struct Meridian {
    settings: Settings,
    page: Page,
    /// The file, if there's one, how it was when it was read or saved last, and
    /// its form.
    path: Option<PathBuf>,
    stamp: Option<Stamp>,
    form: Form,
    code: bool,

    /// Since when there's something that isn't saved: in seconds after 1970
    /// began.
    since: Option<i64>,
    keeper: Keeper,
    /// The version that was kept or saved last; and the last one seen, since
    /// when it's there, and since when there's something to keep.
    kept: u64,
    seen: (u64, Instant),
    unkept: Option<Instant>,
    words: (u64, usize),

    over: Over,
    finding: Option<Finding>,
    note: Option<Note>,
    /// Close it once it's saved.
    closing: bool,
    started: Vec<Child>,
    watcher: Option<File>,
    wants: Vec<Want>,

    hits: Vec<(Area, Press)>,
    mouse: Option<(i32, i32)>,
    pressed: bool,
    /// The last press on the text: where, when, and the how manieth it was.
    last: Option<((i32, i32), Instant, usize)>,
    pulled: Press,
    by_keys: bool,
    front: bool,
    held: u32,
    whole: Area,
    different: bool,
}

fn seconds() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// What Tab puts into a text: what's already used there.
fn tab_of(path: Option<&Path>, code: bool, lines: &[String]) -> String {
    let name = path.and_then(Path::file_name).unwrap_or_default().to_string_lossy().to_lowercase();
    let tabs = lines.iter().take(5000).any(|line| line.starts_with('\t'));
    if !code || tabs || name == "makefile" || name.ends_with(".mk") || name.ends_with(".go") {
        return "\t".into();
    }
    // (The smallest step there is.)
    let steps = lines.iter().take(5000).map(|line| line.len() - line.trim_start_matches(' ').len()).filter(|step| *step == 2);
    " ".repeat(if steps.count() > 0 { 2 } else { 4 })
}

impl Meridian {
    fn new(path: Option<PathBuf>, whole: Area) -> Meridian {
        let text = Text::new("");
        let settings_folder = settings::place().parent().unwrap_or(Path::new("/")).to_path_buf();
        let mut new = Meridian {
            settings: Settings::load(),
            page: Page::new(text, Look::of(false), draw::page_area(whole)),
            path: None,
            stamp: None,
            form: Form::default(),
            code: false,
            since: None,
            keeper: Keeper::default(),
            kept: 0,
            seen: (0, Instant::now()),
            unkept: None,
            words: (u64::MAX, 0),
            over: Over::None,
            finding: None,
            note: None,
            closing: false,
            started: Vec::new(),
            watcher: sys::watch(&[&settings_folder]).ok(),
            wants: Vec::new(),
            hits: Vec::new(),
            mouse: None,
            pressed: false,
            last: None,
            pulled: Press::Nothing,
            by_keys: false,
            front: true,
            held: 0,
            whole,
            different: true,
        };
        match path {
            Some(path) => new.open(&path),
            None => new.look_for_kept(),
        }
        new
    }

    fn name(&self) -> String {
        self.path.as_deref().map_or("Untitled".into(), shown)
    }

    /// The folder that it's in, as people say it.
    fn place(&self) -> String {
        let Some(folder) = self.path.as_deref().and_then(Path::parent) else { return "New".into() };
        let home = files::home();
        let (first, rest) = match folder.strip_prefix(&home) {
            Ok(rest) if home != Path::new("/") => ("Home", rest),
            _ => ("Velora", folder.strip_prefix("/").unwrap_or(folder)),
        };
        std::iter::once(first.to_string()).chain(rest.iter().map(|part| shown(Path::new(part)))).collect::<Vec<_>>().join(" / ")
    }

    /// The folder to begin in when a file is to be chosen.
    fn folder(&self) -> PathBuf {
        let documents = files::home().join("Documents");
        let own = self.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        own.unwrap_or(if documents.is_dir() { documents } else { files::home() })
    }

    fn open(&mut self, path: &Path) {
        let path = file::full(path);
        let (text, form, stamp) = match file::read(&path) {
            Ok(read) => read,
            // (It will be there once it's saved.)
            Err(error) if error.kind() == io::ErrorKind::NotFound && path.parent().is_some_and(Path::is_dir) => Default::default(),
            Err(error) => return self.say(format!("“{}” can’t be opened: {}", shown(&path), why(&error)), true),
        };
        self.code = file::is_code(Some(&path), first_line(&text));
        (self.path, self.form, self.stamp) = (Some(path), form, stamp);
        self.have(Text::new(&text));
        self.look_for_kept();
    }

    fn have(&mut self, text: Text) {
        let look = Look::of(self.code);
        self.page = Page::new(text, look, draw::page_area(self.whole));
        self.page.tab = tab_of(self.path.as_deref(), self.code, self.page.text.lines());
        (self.kept, self.seen, self.unkept, self.since) = (0, (0, Instant::now()), None, None);
        self.words.0 = u64::MAX;
        self.different = true;
        self.wants.push(Want::Title);
    }

    /// Whether something was left from the last time that isn't in the file.
    fn look_for_kept(&mut self) {
        let now = self.page.text.lines().join("\n");
        for kept in self.keeper.find(self.path.as_deref()) {
            if kept.text == now {
                kept.throw_away();
            } else {
                self.ask(Question::Kept(kept));
                break;
            }
        }
    }

    fn say(&mut self, text: String, bad: bool) {
        self.note = Some(Note { text, bad, until: Instant::now() + NOTE });
        self.different = true;
    }

    fn ask(&mut self, question: Question) {
        let usual = question.usual();
        (self.over, self.different) = (Over::Ask(question, usual), true);
    }

    fn choose(&mut self, saving: bool) {
        let folder = self.folder();
        let chooser = if saving {
            Chooser::to_save(&folder, &self.path.as_deref().map_or("Untitled.txt".into(), shown))
        } else {
            Chooser::to_open(&folder)
        };
        self.over = Over::Choose(Box::new(chooser));
    }

    /// Save it, if nothing has to be asked first.
    fn save(&mut self) {
        let Some(path) = self.path.clone() else { return self.choose(true) };
        if file::stamp(&path) != self.stamp && file::stamp(&path).is_some() {
            return self.ask(Question::Elsewhere);
        }
        self.save_to(&path);
    }

    fn save_to(&mut self, path: &Path) {
        self.different = true;
        let bytes = file::bytes(self.page.text.lines(), self.form);
        match file::save(path, &bytes) {
            Ok(stamp) => {
                let path = file::full(path);
                if self.path.as_ref() != Some(&path) {
                    let code = file::is_code(Some(&path), first_line(&self.page.text.lines()[0]));
                    self.path = Some(path);
                    if code != self.code {
                        self.set_kind(code);
                    }
                    self.wants.push(Want::Title);
                }
                self.stamp = stamp;
                self.page.text.is_saved();
                self.keeper.forget();
                (self.kept, self.unkept, self.since) = (self.page.text.version(), None, None);
                if self.note.as_ref().is_some_and(|note| note.bad) {
                    self.note = None;
                }
                if self.closing {
                    self.wants.push(Want::Close);
                }
            }
            Err(error) => {
                self.closing = false;
                self.say(format!("It isn’t saved: {}", why(&error)), true);
            }
        }
    }

    fn close(&mut self) {
        self.closing = false;
        if self.page.text.is_changed() { self.ask(Question::Closing) } else { self.wants.push(Want::Close) }
    }

    fn set_kind(&mut self, code: bool) {
        let old = self.page.look();
        self.code = code;
        self.page.tab = tab_of(self.path.as_deref(), code, self.page.text.lines());
        self.page.set_look(Look { wrap: old.wrap, ..Look::of(code) });
    }

    fn answer(&mut self, index: usize) {
        let Over::Ask(question, _) = std::mem::replace(&mut self.over, Over::None) else { return };
        self.different = true;
        let answer = question.answers()[index].0;
        match (question, answer) {
            (Question::Closing, Answer::Lose) => {
                self.keeper.forget();
                // (Nothing is to be kept of it any more.)
                self.kept = self.page.text.version();
                self.wants.push(Want::Close);
            }
            (Question::Closing, Answer::Main) => {
                self.closing = true;
                self.save();
            }
            (Question::Kept(kept), Answer::Lose) => kept.throw_away(),
            (Question::Kept(kept), Answer::Main) => {
                self.page.text.become_other(kept.text.clone());
                self.page.changed();
                // (Only once there's another copy.)
                if self.keep() {
                    kept.throw_away();
                }
            }
            (Question::Taken(_, chooser), Answer::Cancel) => self.over = Over::Choose(chooser),
            (Question::Taken(path, _), _) => self.save_to(&path),
            (Question::Elsewhere, Answer::Main) => {
                if let Some(path) = self.path.clone() {
                    self.save_to(&path);
                }
            }
            _ => self.closing = false,
        }
    }

    /// What was said in the window for choosing a file.
    fn hear(&mut self, said: Said) {
        self.different = true;
        match said {
            Said::Nothing => {}
            Said::Cancel => (self.over, self.closing) = (Over::None, false),
            Said::Copy(text) => self.wants.push(Want::Copy(text)),
            Said::Paste => self.wants.push(Want::Paste),
            Said::Take(path) => {
                let Over::Choose(chooser) = std::mem::replace(&mut self.over, Over::None) else { return };
                if chooser.is_for_saving() {
                    let own = self.path.as_ref() == Some(&file::full(&path));
                    if own {
                        self.save();
                    } else if is_there(&path) {
                        self.ask(Question::Taken(path, chooser));
                    } else {
                        self.save_to(&path);
                    }
                } else if self.path.is_none() && !self.page.text.is_changed() && self.page.text.is_empty() {
                    self.open(&path);
                } else {
                    self.another(Some(path));
                }
            }
        }
    }

    /// Another window, with that file or empty.
    fn another(&mut self, path: Option<PathBuf>) {
        let own = std::env::current_exe().unwrap_or("/bin/meridian".into());
        // ("--": whatever it's called, it's a file.)
        let words: Vec<OsString> = path.map_or(Vec::new(), |path| vec!["--".into(), path.into()]);
        match Command::new(own).args(words).stdin(Stdio::null()).spawn() {
            Ok(child) => self.started.push(child),
            Err(error) => self.say(format!("There’s no other window: {}", why(&error)), true),
        }
    }

    /// Make a copy of what isn't saved.
    fn keep(&mut self) -> bool {
        (self.kept, self.unkept) = (self.page.text.version(), None);
        if !self.page.text.is_changed() {
            self.keeper.forget();
            return true;
        }
        match self.keeper.keep(self.path.as_deref(), self.page.text.lines()) {
            Ok(()) => true,
            Err(error) => {
                self.say(format!("No copy can be kept of what isn’t saved: {}", why(&error)), true);
                false
            }
        }
    }

    fn act(&mut self, action: Action) {
        self.different = true;
        if !matches!(action, Action::Smaller | Action::Larger | Action::Size) {
            self.over = Over::None;
        }
        match action {
            Action::New => self.another(None),
            Action::Open => self.choose(false),
            Action::Save => {
                if self.page.text.is_changed() || self.path.is_none() || self.stamp.is_none() {
                    self.save();
                }
            }
            Action::SaveAs => self.choose(true),
            Action::Undo => {
                self.page.text.undo();
                self.page.changed();
            }
            Action::Redo => {
                self.page.text.redo();
                self.page.changed();
            }
            Action::Menu => self.over = Over::Menu { at: None, reached: None },
            Action::Line => self.over = Over::Line(Field::new(96)),
            Action::Wrap => self.set_look(|look| look.wrap = !look.wrap),
            Action::Numbers => self.set_look(|look| look.numbers = !look.numbers),
            Action::Smaller => self.set_look(|look| look.size = (look.size - 1).max(SMALLEST)),
            Action::Larger => self.set_look(|look| look.size = (look.size + 1).min(LARGEST)),
            Action::Size => {}
            Action::Kind => self.set_kind(!self.code),
            Action::Cut => {
                let did = self.page.cut();
                self.done(did);
            }
            Action::Copy => {
                let did = self.page.copy();
                self.done(did);
            }
            Action::Paste => self.wants.push(Want::Paste),
            Action::All => {
                let end = self.page.text.end();
                self.page.text.choose(Place::default(), end);
            }
            Action::Find => self.begin_finding(),
            Action::CloseFind => self.finding = None,
            Action::Previous => self.find_next(false),
            Action::Next => self.find_next(true),
            Action::Replace => self.replace(),
            Action::ReplaceAll => self.replace_all(),
        }
    }

    fn set_look(&mut self, change: impl FnOnce(&mut Look)) {
        let mut look = self.page.look();
        change(&mut look);
        self.page.set_look(look);
    }

    fn done(&mut self, did: Did) {
        match did {
            Did::Copy(text) | Did::Cut(text) => self.wants.push(Want::Copy(text)),
            Did::Paste => self.wants.push(Want::Paste),
            _ => {}
        }
    }

    fn begin_finding(&mut self) {
        let (from, to) = self.page.text.chosen();
        let mut finding = self.finding.take().unwrap_or_else(|| Finding { find: Field::new(draw::FIND_ROOM), with: Field::new(draw::WITH_ROOM), keys: None, from, found: Vec::new(), version: u64::MAX });
        (finding.from, finding.keys) = (from, Some(Which::Find));
        finding.find.choose_all();
        if from != to && from.line == to.line {
            finding.find.insert(&self.page.text.between(from, to));
            finding.find.choose_all();
        }
        finding.version = u64::MAX;
        self.finding = Some(finding);
        self.look_again(true);
    }

    /// Find what's to be found, if the text or that has changed; and go there.
    fn look_again(&mut self, go: bool) {
        let Some(finding) = &mut self.finding else { return };
        if finding.version != self.page.text.version() {
            finding.found = self.page.text.find(finding.find.text());
            finding.version = self.page.text.version();
        }
        if go {
            let from = finding.from;
            if let Some(found) = finding.found.iter().find(|found| found.from() >= from).or(finding.found.first()).copied() {
                self.go_to(found);
            } else {
                self.page.text.go(from, false);
            }
        }
        self.different = true;
    }

    fn go_to(&mut self, found: Found) {
        self.page.text.choose(found.from(), found.to());
        self.page.show_there();
    }

    /// Which of those found is chosen.
    fn current(&self) -> Option<usize> {
        let chosen = self.page.text.chosen();
        self.finding.as_ref()?.found.iter().position(|found| (found.from(), found.to()) == chosen)
    }

    fn find_next(&mut self, on: bool) {
        self.look_again(false);
        let Some(finding) = &mut self.finding else { return };
        let (from, to) = self.page.text.chosen();
        let found = &finding.found;
        let next = if on { found.iter().find(|found| found.from() >= to && found.from() > from).or(found.first()) } else { found.iter().rev().find(|found| found.from() < from).or(found.last()) };
        if let Some(&next) = next {
            finding.from = next.from();
            self.go_to(next);
        }
    }

    fn replace(&mut self) {
        self.look_again(false);
        let (Some(index), Some(finding)) = (self.current(), &self.finding) else { return self.find_next(true) };
        let (one, with) = (finding.found[index], finding.with.text().to_string());
        self.page.text.replace(&[one], &with);
        self.page.changed();
        let at = self.page.text.at();
        self.look_again(false);
        if let Some(finding) = &mut self.finding {
            finding.from = at;
        }
        self.look_again(true);
    }

    fn replace_all(&mut self) {
        self.look_again(false);
        let Some(finding) = &self.finding else { return };
        let (found, with) = (finding.found.clone(), finding.with.text().to_string());
        if found.is_empty() {
            return;
        }
        self.page.text.replace(&found, &with);
        self.page.changed();
        self.look_again(false);
        let times = if found.len() == 1 { "Replaced once".into() } else { format!("Replaced {} times", found.len()) };
        self.say(times, false);
    }

    fn go_to_line(&mut self) {
        let Over::Line(field) = std::mem::replace(&mut self.over, Over::None) else { return };
        self.different = true;
        if let Ok(line) = field.text().trim().parse::<usize>() {
            let last = self.page.text.lines().len();
            self.page.text.go(Place::new(line.clamp(1, last) - 1, 0), false);
            self.page.show_there();
        }
    }

    fn field(&mut self, which: Which) -> Option<&mut Field> {
        match (which, &mut self.over, &mut self.finding) {
            (Which::Line, Over::Line(field), _) => Some(field),
            (Which::Find, _, Some(finding)) => Some(&mut finding.find),
            (Which::With, _, Some(finding)) => Some(&mut finding.with),
            _ => None,
        }
    }

    /// The field that has the keys, if it's one.
    fn active(&self) -> Option<Which> {
        match &self.over {
            Over::Line(_) => Some(Which::Line),
            Over::None => self.finding.as_ref().and_then(|finding| finding.keys),
            _ => None,
        }
    }

    /// What's written in a field is another now.
    fn field_changed(&mut self, which: Which) {
        if which == Which::Find {
            if let Some(finding) = &mut self.finding {
                finding.version = u64::MAX;
            }
            self.look_again(true);
        }
    }

    fn pasted(&mut self, text: &str) {
        self.different = true;
        if let Over::Choose(chooser) = &mut self.over {
            return chooser.insert(text);
        }
        if let Some(which) = self.active() {
            if let Some(field) = self.field(which) {
                field.insert(text);
            }
            return self.field_changed(which);
        }
        if let Over::None = self.over {
            self.page.text.insert(text);
            self.page.changed();
        }
    }

    fn under(&self, x: i32, y: i32) -> Press {
        self.hits.iter().rev().find(|(area, _)| area.has(x, y)).map_or(Press::Nothing, |(_, press)| *press)
    }

    fn press(&mut self, x: i32, y: i32, right: bool) {
        (self.different, self.by_keys) = (true, false);
        if let Over::Choose(chooser) = &mut self.over {
            if !right {
                let said = chooser.press(x, y, self.held);
                self.hear(said);
            }
            return;
        }
        let press = self.under(x, y);
        if let Over::Line(_) = self.over
            && !matches!(press, Press::Field(Which::Line, _) | Press::Nothing)
        {
            self.over = Over::None;
        }
        match press {
            Press::Page => {
                self.note = None;
                if let Some(finding) = &mut self.finding {
                    finding.keys = None;
                }
                if right {
                    self.page.press_other(x, y);
                    self.over = Over::Menu { at: Some((x, y)), reached: None };
                    return;
                }
                let near = |(there_x, there_y): (i32, i32)| (there_x - x).abs() < 5 && (there_y - y).abs() < 5;
                let times = self.last.filter(|(there, when, _)| near(*there) && when.elapsed() < DOUBLE).map_or(1, |(.., times)| times + 1);
                self.last = Some(((x, y), Instant::now(), times));
                self.page.press(x, y, times, self.held & SHIFT != 0);
                self.pulled = press;
            }
            Press::Away => self.over = Over::None,
            _ if right => {}
            Press::Bar => {
                self.pulled = press;
                self.page.pull_bar(y);
            }
            Press::Field(which, area) => {
                let choosing = self.held & SHIFT != 0;
                if let Some(finding) = self.finding.as_mut().filter(|_| which != Which::Line) {
                    finding.keys = Some(which);
                }
                if let Some(field) = self.field(which) {
                    field.press(x - area.left, choosing);
                }
                self.pulled = press;
            }
            Press::Do(action) => self.act(action),
            Press::Answer(index) => self.answer(index),
            Press::Nothing => {}
        }
    }

    fn move_to(&mut self, x: i32, y: i32) {
        let before = self.mouse.map(|(x, y)| self.under(x, y));
        self.mouse = Some((x, y));
        if let Over::Choose(chooser) = &mut self.over {
            if self.pressed {
                chooser.pull(x, y);
            }
            self.different = true;
            return;
        }
        match self.pulled {
            Press::Page => self.page.pull(x, y),
            Press::Bar => self.page.pull_bar(y),
            Press::Field(which, area) => {
                if let Some(field) = self.field(which) {
                    field.press(x - area.left, true);
                }
            }
            _ => {
                if before == Some(self.under(x, y)) {
                    return;
                }
                if let Over::Menu { reached, .. } = &mut self.over {
                    *reached = None;
                }
            }
        }
        self.different = true;
    }

    fn let_go(&mut self) {
        (self.pressed, self.pulled, self.different) = (false, Press::Nothing, true);
        self.page.let_go();
        if let Over::Choose(chooser) = &mut self.over {
            chooser.let_go();
        }
    }

    fn wheel(&mut self, up: i32) {
        self.different = true;
        match &mut self.over {
            Over::Choose(chooser) => chooser.wheel(up),
            Over::None if self.held & CONTROL != 0 => self.act(if up > 0 { Action::Larger } else { Action::Smaller }),
            Over::None => self.page.scroll(-up.signum() * 60, self.held & SHIFT != 0),
            _ => {}
        }
    }

    fn key(&mut self, code: u32) {
        (self.different, self.by_keys) = (true, true);
        let held = self.held;
        match &mut self.over {
            Over::Choose(chooser) => {
                let said = chooser.key(code, held);
                return self.hear(said);
            }
            Over::Menu { at, reached } => {
                let actions: &[Option<Action>] = if at.is_some() { &EDIT } else { &MENU };
                let there: Vec<usize> = (0..actions.len()).filter(|&index| actions[index].is_some()).collect();
                let now = reached.and_then(|reached| there.iter().position(|&index| index == reached));
                let on_size = reached.is_some_and(|index| actions[index] == Some(Action::Size));
                match code {
                    DOWN | TAB => *reached = Some(there[now.map_or(0, |now| (now + 1) % there.len())]),
                    UP => *reached = Some(there[now.map_or(there.len() - 1, |now| (now + there.len() - 1) % there.len())]),
                    LEFT if on_size => self.act(Action::Smaller),
                    RIGHT if on_size => self.act(Action::Larger),
                    ENTER | ENTER_TOO => {
                        if let Some(action) = reached.and_then(|index| actions[index]) {
                            self.act(action);
                        }
                    }
                    ESCAPE | MENU_KEY | F10 => self.over = Over::None,
                    _ => {}
                }
                return;
            }
            Over::Ask(question, reached) => {
                let answers = question.answers();
                match code {
                    ESCAPE => {
                        let cancel = answers.iter().position(|(answer, _)| *answer == Answer::Cancel).unwrap_or(0);
                        self.answer(cancel);
                    }
                    ENTER | ENTER_TOO => {
                        let reached = *reached;
                        self.answer(reached);
                    }
                    RIGHT | TAB if held & SHIFT == 0 => *reached = (*reached + 1) % answers.len(),
                    LEFT | TAB => *reached = (*reached + answers.len() - 1) % answers.len(),
                    _ => {}
                }
                return;
            }
            Over::Line(_) if matches!(code, ENTER | ENTER_TOO) => return self.go_to_line(),
            Over::Line(_) if code == ESCAPE => return self.over = Over::None,
            Over::Line(_) | Over::None => {}
        }
        // What counts wherever the keys go.
        let letter = character(code, 0).filter(|_| held & CONTROL != 0 && held & ALT == 0);
        let action = match (letter, held & SHIFT != 0) {
            (Some('s'), false) => Some(Action::Save),
            (Some('s'), true) => Some(Action::SaveAs),
            (Some('o'), false) => Some(Action::Open),
            (Some('n'), false) => Some(Action::New),
            (Some('f' | 'h'), false) => Some(Action::Find),
            (Some('g'), false) => Some(Action::Line),
            (Some('=' | '+'), _) => Some(Action::Larger),
            (Some('-'), _) => Some(Action::Smaller),
            (Some('w' | 'q'), false) => return self.close(),
            _ if code == F3 && self.finding.is_some() => Some(if held & SHIFT != 0 { Action::Previous } else { Action::Next }),
            _ if code == F10 => Some(Action::Menu),
            _ => None,
        };
        if let Some(action) = action {
            self.act(action);
            if letter == Some('h') && let Some(finding) = &mut self.finding {
                finding.keys = Some(if finding.find.text().is_empty() { Which::Find } else { Which::With });
            }
            return;
        }
        if let Some(which) = self.active() {
            return self.key_in_field(which, code);
        }
        match code {
            ESCAPE => {
                // One thing after the other.
                if self.note.take().is_none() && self.finding.take().is_none() {
                    let at = self.page.text.at();
                    self.page.text.go(at, false);
                }
            }
            MENU_KEY => {
                let (x, y) = self.page.cursor();
                self.over = Over::Menu { at: Some((x, y + 24)), reached: Some(0) };
            }
            _ => {
                let did = self.page.key(code, held);
                self.done(did);
            }
        }
    }

    fn key_in_field(&mut self, which: Which, code: u32) {
        let held = self.held;
        if which != Which::Line {
            match code {
                ESCAPE => return self.act(Action::CloseFind),
                ENTER | ENTER_TOO if which == Which::With => return self.act(if held & CONTROL != 0 { Action::ReplaceAll } else { Action::Replace }),
                ENTER | ENTER_TOO => return self.act(if held & SHIFT != 0 { Action::Previous } else { Action::Next }),
                UP => return self.act(Action::Previous),
                DOWN => return self.act(Action::Next),
                TAB => {
                    if let Some(finding) = &mut self.finding {
                        finding.keys = Some(if which == Which::Find { Which::With } else { Which::Find });
                    }
                    return;
                }
                _ => {}
            }
        }
        // (Undoing is for the text, wherever the keys go.)
        match (character(code, 0), held & (CONTROL | SHIFT)) {
            (Some('z'), CONTROL) => return self.act(Action::Undo),
            (Some('z'), BOTH) | (Some('y'), CONTROL) => return self.act(Action::Redo),
            _ => {}
        }
        let Some(field) = self.field(which) else { return };
        let did = field.key(code, held);
        if matches!(did, Did::Changed | Did::Cut(_)) {
            self.field_changed(which);
        }
        self.done(did);
    }

    fn resize(&mut self, whole: Area) {
        (self.whole, self.different) = (whole, true);
        self.page.set_area(draw::page_area(whole));
    }

    /// What has to be done now and then, and when it's time to look again.
    fn tick(&mut self) -> Duration {
        self.started.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        let now = Instant::now();
        let mut next = Duration::from_secs(5);
        if let Some(note) = &self.note {
            if now >= note.until {
                (self.note, self.different) = (None, true);
            } else {
                next = next.min(note.until - now);
            }
        }
        let version = self.page.text.version();
        if version != self.seen.0 {
            self.seen = (version, now);
            self.unkept.get_or_insert(now);
            self.since = if self.page.text.is_changed() { self.since.or_else(|| Some(seconds())) } else { None };
            if self.finding.is_some() {
                self.look_again(false);
            }
        }
        if let Some(since) = self.unkept.filter(|_| version != self.kept) {
            let due = (self.seen.1 + QUIET).min(since + LONG);
            if now >= due {
                self.keep();
            } else {
                next = next.min(due - now);
            }
        }
        // (Beyond the edge it goes on while the button is held.)
        if let (Press::Page, true, Some((x, y))) = (self.pulled, self.page.is_pulled(), self.mouse) {
            let area = draw::page_area(self.whole);
            if y < area.top || y >= area.bottom {
                self.page.pull(x, y);
                self.different = true;
                next = Duration::from_millis(30);
            }
        }
        next
    }

    /// How many words there are, or lines if there are many.
    fn length(&mut self) -> String {
        let lines = self.page.text.lines().len();
        if self.code || lines > COUNTED {
            return if lines == 1 { "1 line".into() } else { format!("{lines} lines") };
        }
        if self.words.0 != self.page.text.version() {
            self.words = (self.page.text.version(), self.page.text.words());
        }
        if self.words.1 == 1 { "1 word".into() } else { format!("{} words", self.words.1) }
    }

    /// Its heading, and a line more.
    fn question(&self, question: &Question) -> (String, String) {
        let when = |seconds_then: i64| clock::when(seconds_then, seconds(), self.settings.zone, self.settings.twelve_hours).replace("Today, ", "");
        match question {
            Question::Closing => {
                let since = self.since.map_or(String::new(), |since| format!(" since {}", when(since)));
                (format!("Save the changes to {}?", self.name()), format!("Without saving, what you wrote{since} is lost."))
            }
            Question::Kept(kept) => ("There’s text that was never saved".into(), format!("From {}. It’s different from what’s here now.", when(kept.when))),
            Question::Taken(path, _) => (format!("“{}” is there already", shown(path)), "What’s in it now would be lost.".into()),
            Question::Elsewhere => (format!("“{}” has changed", self.name()), "Another program wrote to it since. That would be lost.".into()),
        }
    }
}

const BOTH: u32 = CONTROL | SHIFT;
const ESCAPE: u32 = 1;
const TAB: u32 = 15;
const ENTER: u32 = 28;
const ENTER_TOO: u32 = 96;
const F3: u32 = 61;
const F10: u32 = 68;
const UP: u32 = 103;
const LEFT: u32 = 105;
const RIGHT: u32 = 106;
const DOWN: u32 = 108;
const MENU_KEY: u32 = 127;

fn run() -> io::Result<()> {
    let path = std::env::args_os().skip(1).find(|word| word != "--").map(PathBuf::from);
    let mut window = Window::open("Meridian", WIDTH, HEIGHT)?;
    window.set_program("meridian");
    window.set_least(LEAST.0, LEAST.1);
    let mut meridian = Meridian::new(path, window.picture.whole());
    let result = talk(&mut meridian, &mut window);
    // The desktop may have gone: what isn't saved is still kept.
    if result.is_err() && meridian.page.text.is_changed() {
        meridian.keep();
    }
    result
}

fn talk(meridian: &mut Meridian, window: &mut Window) -> io::Result<()> {
    loop {
        let patience = meridian.tick();
        for want in std::mem::take(&mut meridian.wants) {
            match want {
                Want::Copy(text) => window.copy(&text),
                Want::Paste => window.paste()?,
                Want::Title => window.set_title(&meridian.name()),
                Want::Close => return Ok(()),
            }
        }
        if meridian.different && window.is_free() {
            meridian.different = false;
            meridian.hits = draw::draw(meridian, &mut window.picture);
            window.show(meridian.whole);
        }
        window.watch(meridian.watcher.as_ref().map(|file| (file.as_raw_fd(), false)));
        match window.event(Some(patience))? {
            Some(Event::Size) => meridian.resize(window.picture.whole()),
            Some(Event::Pointer(x, y)) => meridian.move_to(x, y),
            Some(Event::Away) => (meridian.mouse, meridian.different) = (None, true),
            Some(Event::Button(code, down)) => {
                let right = code == RIGHT_BUTTON as u32;
                if !right && code != LEFT_BUTTON as u32 {
                    continue;
                }
                if !down {
                    meridian.let_go();
                } else if let Some((x, y)) = meridian.mouse {
                    meridian.pressed = !right;
                    meridian.press(x, y, right);
                }
            }
            Some(Event::Wheel(up)) => meridian.wheel(up),
            Some(Event::Key(code, true)) => meridian.key(code),
            Some(Event::Pasted) => {
                let text = window.pasted();
                meridian.pasted(&text);
            }
            Some(Event::Held(held)) => meridian.held = held,
            Some(Event::Front(front)) => (meridian.front, meridian.different) = (front, true),
            Some(Event::File) => {
                if let Some(watcher) = &mut meridian.watcher {
                    while matches!(watcher.read(&mut [0; 4096]), Ok(1..)) {}
                }
                (meridian.settings, meridian.different) = (Settings::load(), true);
            }
            Some(Event::Close) => meridian.close(),
            Some(Event::Key(_, false) | Event::Free) | None => {}
        }
    }
}

fn main() -> ExitCode {
    client::end("meridian", run())
}
