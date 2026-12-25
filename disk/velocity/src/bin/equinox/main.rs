//! equinox [FOLDER]: the file manager. `velocity::files` does what's done to
//! files, in a thread of its own; `draw` says how it looks; here is what the
//! mouse and the keys do.

mod draw;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use draw::Layout;
use velocity::client::{self, Event, Window};
use velocity::devices::{LEFT_BUTTON, RIGHT_BUTTON};
use velocity::field::{Did, Field};
use velocity::files::{self, By, Clash, Entry, Kind, Outcome, Progress, Work, shown, size, why};
use velocity::icon::{self, Icon};
use velocity::picture::Area;
use velocity::settings::{self, Settings};
use velocity::terminal::keys::{ALT, CONTROL, SHIFT, character};
use velocity::{clock, sys};

const WIDTH: usize = 920;
const HEIGHT: usize = 574;
const LEAST: (i32, i32) = (560, 380);
const DOUBLE: Duration = Duration::from_millis(400);
/// How long a note stays.
const NOTE: Duration = Duration::from_secs(8);
/// What takes less isn't worth telling of.
const SOON: Duration = Duration::from_millis(300);
/// Many changes at once are looked at together.
const SETTLE: Duration = Duration::from_millis(80);

#[derive(Clone, PartialEq, Eq, Debug)]
enum Place {
    Folder(PathBuf),
    Trash,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Open,
    Rename,
    Copy,
    Move,
    Trash,
    PutBack,
    Erase,
    EmptyTrash,
    NewFolder,
    Hidden,
    Terminal,
    CopyHere,
    MoveHere,
    /// Not to copy or move after all; and to stop what's going on.
    Cancel,
    Stop,
    Undo,
}

impl Action {
    fn words(self) -> &'static str {
        match self {
            Action::Open => "Open",
            Action::Rename => "Rename",
            Action::Copy => "Copy",
            Action::Move => "Move to…",
            Action::Trash => "Trash",
            Action::PutBack => "Put back",
            Action::Erase => "Delete for good",
            Action::EmptyTrash => "Empty the Trash",
            Action::NewFolder => "New folder",
            Action::Hidden => "Show hidden files",
            Action::Terminal => "Open a terminal here",
            Action::CopyHere => "Copy here",
            Action::MoveHere => "Move here",
            Action::Cancel => "Cancel",
            Action::Stop => "Stop",
            Action::Undo => "Undo",
        }
    }

    fn keys(self) -> &'static str {
        match self {
            Action::Open => "Enter",
            Action::Rename => "F2",
            Action::Copy => "Ctrl C",
            Action::Move => "Ctrl X",
            Action::Trash | Action::Erase => "Del",
            Action::NewFolder => "Ctrl N",
            Action::Hidden => "Ctrl H",
            Action::CopyHere | Action::MoveHere => "Ctrl V",
            _ => "",
        }
    }

    fn icon(self) -> Option<&'static Icon> {
        Some(match self {
            Action::Open => &icon::OPEN,
            Action::Rename => &icon::RENAME,
            Action::Copy | Action::CopyHere => &icon::COPY,
            Action::Move | Action::MoveHere => &icon::MOVE,
            Action::Trash | Action::Erase | Action::EmptyTrash => &icon::TRASH,
            Action::PutBack => &icon::PUT_BACK,
            Action::NewFolder => &icon::PLUS,
            Action::Hidden => &icon::EYE,
            Action::Terminal => &icon::TERMINAL_SIGN,
            Action::Cancel | Action::Stop | Action::Undo => return None,
        })
    }

    fn is_dangerous(self) -> bool {
        matches!(self, Action::Trash | Action::Erase | Action::EmptyTrash)
    }
}

/// What a press does.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Press {
    Nothing,
    Go(Place),
    Back,
    On,
    Grid(bool),
    Sort(By),
    Thing(usize),
    /// Beside the things.
    Empty,
    Do(Action),
    Answer(usize),
    /// Beside the menu.
    Away,
    Scrollbar,
    /// The name that's being changed; and where its text is.
    Field(Area),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Answer {
    Cancel,
    Replace,
    KeepBoth,
    Erase,
}

impl Answer {
    fn words(self) -> &'static str {
        match self {
            Answer::Cancel => "Cancel",
            Answer::Replace => "Replace",
            Answer::KeepBoth => "Keep both",
            Answer::Erase => "Delete for good",
        }
    }
}

enum Question {
    /// Names that are taken where things are to go: these, of those.
    Clash { taken: Vec<PathBuf>, what: Vec<PathBuf>, to: PathBuf, moving: bool },
    Erase(Vec<Entry>),
}

impl Question {
    fn answers(&self) -> &'static [Answer] {
        match self {
            Question::Clash { .. } => &[Answer::Cancel, Answer::Replace, Answer::KeepBoth],
            Question::Erase(_) => &[Answer::Cancel, Answer::Erase],
        }
    }
}

struct Naming {
    path: PathBuf,
    field: Field,
    fault: Option<String>,
}

/// What's over the things, and has the keys.
enum Over {
    None,
    /// (Without an action it's a line.)
    Menu { at: (i32, i32), actions: Vec<Option<Action>>, reached: Option<usize> },
    Naming(Naming),
    /// And the answer that Enter gives.
    Ask(Question, usize),
}

struct Note {
    text: String,
    bad: bool,
    undo: Vec<Entry>,
    until: Instant,
}

struct Job {
    work: Work,
    progress: Arc<Progress>,
    thread: JoinHandle<Outcome>,
    since: Instant,
}

struct Equinox {
    settings: Settings,
    place: Place,
    before: Vec<Place>,
    after: Vec<Place>,
    entries: Vec<Entry>,
    /// Why there are none.
    trouble: Option<String>,
    /// How many things are in the folders that were seen.
    counts: RefCell<HashMap<PathBuf, String>>,
    sticks: Vec<PathBuf>,
    watcher: Option<File>,
    /// Something is different there, since then.
    stale: Option<Instant>,
    now: i64,

    grid: bool,
    hidden: bool,
    by: By,
    backwards: bool,
    shift: i32,

    chosen: BTreeSet<PathBuf>,
    /// The one that the keys go on from, and the one that Shift chooses from.
    at: Option<PathBuf>,
    from: Option<PathBuf>,
    /// The keyboard was used last, not the mouse.
    by_keys: bool,
    typed: (String, Option<Instant>),

    over: Over,
    /// What's to be copied, or moved, to where the person goes now.
    carried: Option<(Vec<PathBuf>, bool)>,
    note: Option<Note>,
    job: Option<Job>,
    started: Vec<Child>,

    hits: Vec<(Area, Press)>,
    mouse: Option<(i32, i32)>,
    pressed: bool,
    pulling: bool,
    in_field: Option<Area>,
    last: Option<(PathBuf, Instant)>,
    held: u32,
    /// The inside of the window.
    whole: Area,
    /// Something is to be drawn.
    different: bool,
}

fn many(count: usize) -> String {
    if count == 1 { "1 item".into() } else { format!("{count} items") }
}

fn seconds() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}

/// "“plan.md”", or "3 items".
fn called(names: &[String]) -> String {
    match names {
        [name] => format!("“{name}”"),
        _ => many(names.len()),
    }
}

fn names(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|path| shown(path)).collect()
}

/// The sticks that are plugged in: see usb.md.
fn sticks() -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = fs::read_dir("/usb").into_iter().flatten().flatten().map(|one| one.path()).collect();
    all.sort();
    all
}

impl Equinox {
    fn new(place: Place, whole: Area) -> Equinox {
        let mut new = Equinox {
            settings: Settings::load(),
            place,
            before: Vec::new(),
            after: Vec::new(),
            entries: Vec::new(),
            trouble: None,
            counts: RefCell::default(),
            sticks: sticks(),
            watcher: None,
            stale: None,
            now: seconds(),
            grid: true,
            hidden: false,
            by: By::Name,
            backwards: false,
            shift: 0,
            chosen: BTreeSet::new(),
            at: None,
            from: None,
            by_keys: false,
            typed: (String::new(), None),
            over: Over::None,
            carried: None,
            note: None,
            job: None,
            started: Vec::new(),
            hits: Vec::new(),
            mouse: None,
            pressed: false,
            pulling: false,
            in_field: None,
            last: None,
            held: 0,
            whole,
            different: true,
        };
        new.look();
        new
    }

    /// The places at the side: a person's own above, and below the rest.
    fn places(&self) -> (Vec<(&'static Icon, String, Place)>, Vec<(&'static Icon, String, Place)>) {
        let home = files::home();
        let mut above = vec![(&icon::HOME, "Home".to_string(), Place::Folder(home.clone()))];
        for (icon, name) in [(&icon::DOCUMENT, "Documents"), (&icon::DOWNLOAD, "Downloads"), (&icon::PICTURE, "Pictures")] {
            let path = home.join(name);
            if path.is_dir() {
                above.push((icon, name.to_string(), Place::Folder(path)));
            }
        }
        let mut below: Vec<_> = self.sticks.iter().map(|path| (&icon::DISK, self.stick_name(path), Place::Folder(path.clone()))).collect();
        below.push((&icon::DISK, "Velora".to_string(), Place::Folder("/".into())));
        below.push((&icon::TRASH, "Trash".to_string(), Place::Trash));
        (above, below)
    }

    fn stick_name(&self, path: &Path) -> String {
        if self.sticks.len() == 1 { "USB stick".into() } else { format!("USB stick {}", shown(path)) }
    }

    /// The way to here, each with its name.
    fn steps(&self) -> Vec<(String, Place)> {
        let Place::Folder(folder) = &self.place else { return vec![("Trash".into(), Place::Trash)] };
        let home = files::home();
        let mut steps = Vec::new();
        for path in folder.ancestors() {
            let name = if path == Path::new("/") && home != path {
                "Velora".into()
            } else if path == home {
                "Home".into()
            } else if self.sticks.iter().any(|stick| stick == path) {
                self.stick_name(path)
            } else {
                steps.push((shown(path), Place::Folder(path.into())));
                continue;
            };
            steps.push((name, Place::Folder(path.into())));
            break;
        }
        steps.reverse();
        steps
    }

    fn count(&self, entry: &Entry) -> String {
        let mut counts = self.counts.borrow_mut();
        counts.entry(entry.path.clone()).or_insert_with(|| fs::read_dir(&entry.path).map_or("—".into(), |all| many(all.count()))).clone()
    }

    /// What the bar below says and offers. The main one has `true`.
    fn bar(&self) -> Option<(String, Vec<(Action, bool)>)> {
        if let Some(job) = self.job.as_ref().filter(|job| job.since.elapsed() >= SOON) {
            let (doing, names) = match &job.work {
                Work::Put { what, moving, .. } => (if *moving { "Moving" } else { "Copying" }, names(what)),
                Work::Trash(what) => ("Moving to Trash:", names(what)),
                Work::PutBack(what) => ("Putting back", what.iter().map(|one| one.name.clone()).collect()),
                Work::Erase(what) => ("Deleting", what.iter().map(|one| one.name.clone()).collect()),
            };
            let bytes = job.progress.bytes.load(Relaxed);
            let far = if bytes > 0 { format!("  {}", size(bytes)) } else { String::new() };
            return Some((format!("{doing} {}{far}", called(&names)), vec![(Action::Stop, false)]));
        }
        if let Some(note) = &self.note {
            return Some((note.text.clone(), if note.undo.is_empty() { Vec::new() } else { vec![(Action::Undo, true)] }));
        }
        if let Some((what, moving)) = &self.carried {
            let (word, here) = if *moving { ("Move", Action::MoveHere) } else { ("Copy", Action::CopyHere) };
            let mut buttons = vec![(Action::Cancel, false)];
            if matches!(self.place, Place::Folder(_)) {
                buttons.push((here, true));
            }
            return Some((format!("{word} {}: go where it belongs", called(&names(what))), buttons));
        }
        let plain = |actions: &[Action]| Some((String::new(), actions.iter().map(|&action| (action, false)).collect()));
        match (&self.place, self.chosen.len()) {
            (Place::Trash, 0) if self.entries.is_empty() => None,
            (Place::Trash, 0) => plain(&[Action::EmptyTrash]),
            (Place::Trash, _) => plain(&[Action::PutBack, Action::Erase]),
            (_, 0) => None,
            (_, 1) => plain(&[Action::Open, Action::Rename, Action::Copy, Action::Move, Action::Trash]),
            (_, count) => Some((many(count), [Action::Copy, Action::Move, Action::Trash].map(|action| (action, false)).to_vec())),
        }
    }

    /// Its heading, a line more, and what's to be compared: what it is, its
    /// size and when it was changed.
    fn question(&self, question: &Question) -> (String, String, Vec<(String, String, String)>) {
        match question {
            Question::Clash { taken, what, to, moving } => {
                let folder = shown(to);
                let doing = if *moving { "moving" } else { "copying" };
                if taken.len() > 1 {
                    let words = format!("You’re {doing} {} to {folder}. This counts for all of them.", many(what.len()));
                    return (format!("{} names are taken there", taken.len()), words, Vec::new());
                }
                let card = |what: String, path: PathBuf| {
                    let about = fs::metadata(&path).ok();
                    let entry = about.as_ref().map(|about| (about.is_dir(), about.len(), about.modified().ok().and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |time| time.as_secs() as i64)));
                    let (size, when) = entry.map_or(("—".into(), String::new()), |(folder, bytes, changed)| {
                        let when = clock::when(changed, self.now, self.settings.zone, self.settings.twelve_hours);
                        (if folder { "Folder".into() } else { size(bytes) }, when)
                    });
                    (what, size, when)
                };
                let there = to.join(taken[0].file_name().unwrap_or_default());
                let cards = vec![card(format!("The one you’re {doing}"), taken[0].clone()), card(format!("The one in {folder}"), there)];
                (format!("“{}” is there already", shown(&taken[0])), format!("You’re {doing} it to {folder}."), cards)
            }
            Question::Erase(what) => {
                let names: Vec<String> = what.iter().map(|one| one.name.clone()).collect();
                (format!("Delete {} for good?", called(&names)), "Nobody can bring it back.".into(), Vec::new())
            }
        }
    }

    /// See what's here now.
    fn look(&mut self) {
        (self.stale, self.different, self.now) = (None, true, seconds());
        self.counts.borrow_mut().clear();
        // If the folder has gone, the nearest one that's still there.
        if let Place::Folder(folder) = &self.place
            && !folder.is_dir()
            && let Some(there) = folder.ancestors().find(|folder| folder.is_dir())
        {
            self.place = Place::Folder(there.into());
        }
        let settings = settings::place();
        let mut watched = vec![settings.parent().unwrap_or(Path::new("/"))];
        let bin = files::trash().join("files");
        watched.push(match &self.place {
            Place::Folder(folder) => folder,
            Place::Trash => &bin,
        });
        // (Before it's read, so that nothing is missed.)
        self.watcher = sys::watch(&watched).ok();
        let found = match &self.place {
            Place::Folder(folder) => files::list(folder, self.hidden),
            Place::Trash => Ok(files::trashed()),
        };
        self.trouble = found.as_ref().err().map(why);
        self.entries = found.unwrap_or_default();
        files::sort(&mut self.entries, self.by, self.backwards);
        let there: BTreeSet<&PathBuf> = self.entries.iter().map(|entry| &entry.path).collect();
        self.chosen.retain(|path| there.contains(path));
        let gone = |path: &Option<PathBuf>| path.as_ref().is_some_and(|path| !there.contains(path));
        let (at, from) = (gone(&self.at), gone(&self.from));
        let unnamed = matches!(&self.over, Over::Naming(naming) if !there.contains(&naming.path));
        if at {
            self.at = None;
        }
        if from {
            self.from = None;
        }
        if unnamed {
            self.over = Over::None;
        }
        self.shift = self.shift.min(self.layout().most(self.entries.len()));
    }

    fn layout(&self) -> Layout {
        Layout::of(self.whole, self.grid)
    }

    fn arrive(&mut self, place: Place) {
        self.place = place;
        self.chosen.clear();
        (self.at, self.from, self.shift, self.over) = (None, None, 0, Over::None);
        self.look();
    }

    fn go(&mut self, place: Place) {
        if place == self.place {
            return self.look();
        }
        let old = self.place.clone();
        self.arrive(place);
        self.before.push(old);
        self.after.clear();
    }

    fn back(&mut self, on: bool) {
        let (from, to) = if on { (&mut self.after, &mut self.before) } else { (&mut self.before, &mut self.after) };
        if let Some(place) = from.pop() {
            to.push(self.place.clone());
            let old = self.place.clone();
            self.arrive(place);
            // Coming out of a folder, that one is chosen.
            if let Place::Folder(old) = old {
                self.choose_only(&old);
            }
        }
    }

    fn up(&mut self) {
        let Place::Folder(folder) = self.place.clone() else { return };
        if let Some(above) = folder.parent() {
            self.go(Place::Folder(above.into()));
            self.choose_only(&folder);
        }
    }

    fn choose_only(&mut self, path: &Path) {
        if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
            self.chosen = BTreeSet::from([path.to_path_buf()]);
            (self.at, self.from) = (Some(path.into()), Some(path.into()));
            self.shift = self.layout().to_see(index, self.shift);
            self.different = true;
        }
    }

    fn index(&self, path: &Option<PathBuf>) -> Option<usize> {
        self.entries.iter().position(|entry| Some(&entry.path) == path.as_ref())
    }

    /// Choose from where it began up to here.
    fn choose_up_to(&mut self, index: usize) {
        let from = self.index(&self.from).unwrap_or(index);
        self.chosen = self.entries[from.min(index)..=from.max(index)].iter().map(|entry| entry.path.clone()).collect();
        self.at = Some(self.entries[index].path.clone());
        self.from = Some(self.entries[from].path.clone());
    }

    fn chosen_entries(&self) -> Vec<Entry> {
        self.entries.iter().filter(|entry| self.chosen.contains(&entry.path)).cloned().collect()
    }

    fn chosen_paths(&self) -> Vec<PathBuf> {
        self.chosen_entries().into_iter().map(|entry| entry.path).collect()
    }

    fn say(&mut self, text: String, bad: bool, undo: Vec<Entry>) {
        self.note = Some(Note { text, bad, undo, until: Instant::now() + NOTE });
        self.different = true;
    }

    fn start(&mut self, work: Work) {
        // One at a time.
        if self.job.is_some() {
            return self.say("Something is still being done".into(), false, Vec::new());
        }
        self.note = None;
        let progress = Arc::new(Progress::default());
        let (its_work, its_progress) = (work.clone(), progress.clone());
        // (Folders in folders in folders need a deep stack.)
        let thread = thread::Builder::new().stack_size(16 << 20).spawn(move || files::perform(&its_work, &its_progress));
        match thread {
            Ok(thread) => self.job = Some(Job { work, progress, thread, since: Instant::now() }),
            Err(error) => self.say(why(&error), true, Vec::new()),
        }
    }

    fn finish_job(&mut self) {
        let Some(job) = self.job.take_if(|job| job.thread.is_finished()) else { return };
        let outcome = job.thread.join().unwrap_or_default();
        self.look();
        let done: Vec<PathBuf> = outcome.done.iter().filter(|path| self.entries.iter().any(|entry| entry.path == **path)).cloned().collect();
        if let Some(first) = done.first() {
            self.choose_only(&first.clone());
            self.chosen = done.into_iter().collect();
        }
        if let Some(trouble) = outcome.trouble {
            self.say(trouble, true, Vec::new());
        } else if let (Work::Trash(_), false) = (&job.work, outcome.trashed.is_empty()) {
            let names: Vec<String> = outcome.trashed.iter().map(|one| one.name.clone()).collect();
            self.say(format!("{} moved to Trash", called(&names)), false, outcome.trashed);
        } else if let Work::Put { .. } = job.work
            && !outcome.trashed.is_empty()
        {
            self.say("What was there before is in the Trash".into(), false, Vec::new());
        }
    }

    /// Put what's carried here, unless names are taken: then ask first.
    fn put_here(&mut self) {
        let Place::Folder(to) = self.place.clone() else { return };
        if self.job.is_some() {
            return self.say("Something is still being done".into(), false, Vec::new());
        }
        let Some((what, moving)) = self.carried.take() else { return };
        let taken: Vec<PathBuf> = what.iter().filter(|path| path.parent() != Some(&*to) && path.file_name().is_some_and(|name| files::is_there(&to.join(name)))).cloned().collect();
        self.different = true;
        if taken.is_empty() {
            self.start(Work::Put { what, to, moving, clash: Clash::KeepBoth });
        } else {
            self.over = Over::Ask(Question::Clash { taken, what, to, moving }, 2);
        }
    }

    fn answer(&mut self, index: usize) {
        let Over::Ask(question, _) = std::mem::replace(&mut self.over, Over::None) else { return };
        self.different = true;
        let answer = question.answers()[index];
        match question {
            Question::Clash { what, to, moving, .. } => match answer {
                // (They're still carried: it may have been the wrong folder.)
                Answer::Replace => self.start(Work::Put { what, to, moving, clash: Clash::Replace }),
                Answer::KeepBoth => self.start(Work::Put { what, to, moving, clash: Clash::KeepBoth }),
                _ => self.carried = Some((what, moving)),
            },
            Question::Erase(what) if answer == Answer::Erase => self.start(Work::Erase(what)),
            Question::Erase(_) => {}
        }
    }

    fn act(&mut self, action: Action) {
        self.different = true;
        if !matches!(action, Action::Stop) {
            self.over = Over::None;
        }
        let in_trash = self.place == Place::Trash;
        let undo = self.note.take().map(|note| note.undo).unwrap_or_default();
        match action {
            Action::Open => self.open(),
            Action::Rename if self.chosen.len() == 1 && !in_trash => self.begin_naming(),
            Action::Copy | Action::Move if !self.chosen.is_empty() && !in_trash => self.carried = Some((self.chosen_paths(), action == Action::Move)),
            Action::Trash if !self.chosen.is_empty() && !in_trash => self.start(Work::Trash(self.chosen_paths())),
            Action::PutBack if in_trash => self.start(Work::PutBack(self.chosen_entries())),
            Action::Erase if in_trash && !self.chosen.is_empty() => self.over = Over::Ask(Question::Erase(self.chosen_entries()), 0),
            Action::EmptyTrash if in_trash && !self.entries.is_empty() => self.over = Over::Ask(Question::Erase(self.entries.clone()), 0),
            Action::NewFolder => {
                let Place::Folder(folder) = self.place.clone() else { return };
                match files::new_folder(&folder) {
                    Ok(path) => {
                        self.look();
                        self.choose_only(&path);
                        self.begin_naming();
                    }
                    Err(error) => self.say(format!("No folder can be made here: {}", why(&error)), true, Vec::new()),
                }
            }
            Action::Hidden => {
                self.hidden = !self.hidden;
                self.look();
            }
            Action::Terminal => {
                if let Place::Folder(folder) = self.place.clone() {
                    self.run("terminal", &[], &folder);
                }
            }
            Action::CopyHere | Action::MoveHere => self.put_here(),
            Action::Cancel => self.carried = None,
            Action::Stop => {
                if let Some(job) = &self.job {
                    job.progress.stop.store(true, Relaxed);
                }
            }
            Action::Undo if !undo.is_empty() => self.start(Work::PutBack(undo)),
            _ => {}
        }
    }

    fn open(&mut self) {
        // (What's in the Trash has to be put back first.)
        let chosen = self.chosen_entries();
        let [entry] = &chosen[..] else { return };
        if self.place == Place::Trash {
            return self.say("Put it back first, to open it".into(), false, Vec::new());
        }
        if entry.folder {
            return self.go(Place::Folder(entry.path.clone()));
        }
        let folder = entry.path.parent().unwrap_or(Path::new("/")).to_path_buf();
        let path = entry.path.as_os_str().to_os_string();
        match files::kind(&entry.path) {
            // ("--": whatever it's called, it's a file.)
            Ok(Kind::Text) => self.run("terminal", &["--name".into(), "Neovim".into(), "nvim".into(), "--".into(), path], &folder),
            Ok(Kind::Program) => {
                let script = "\"$0\"; echo; echo 'Enter closes this.'; read -r line";
                self.run("terminal", &["--name".into(), entry.name.clone().into(), "/bin/sh".into(), "-c".into(), script.into(), path], &folder);
            }
            Ok(Kind::Other) => self.say(format!("Nothing here can open “{}” yet", entry.name), false, Vec::new()),
            Err(error) => self.say(format!("“{}”: {}", entry.name, why(&error)), true, Vec::new()),
        }
    }

    /// Start one of Velocity's programs.
    fn run(&mut self, name: &str, words: &[std::ffi::OsString], folder: &Path) {
        let beside = std::env::current_exe().ok().map(|own| own.with_file_name(name)).filter(|path| path.exists());
        let program = beside.unwrap_or_else(|| Path::new("/bin").join(name));
        match Command::new(program).args(words).current_dir(folder).stdin(Stdio::null()).spawn() {
            Ok(child) => self.started.push(child),
            Err(error) => self.say(format!("It can’t be opened: {}", why(&error)), true, Vec::new()),
        }
    }

    fn begin_naming(&mut self) {
        let Some(entry) = self.chosen_entries().pop() else { return };
        let Some(index) = self.index(&Some(entry.path.clone())) else { return };
        let room = self.layout().name(self.layout().place(index, 0)).width() - 16;
        let mut field = Field::new(room);
        field.insert(&entry.name);
        field.choose(0, files::stem(&entry.name, entry.folder));
        self.over = Over::Naming(Naming { path: entry.path, field, fault: None });
        self.different = true;
    }

    fn check_name(&mut self) {
        let Over::Naming(naming) = &mut self.over else { return };
        naming.fault = files::fault(naming.path.parent().unwrap_or(Path::new("/")), naming.field.text(), naming.path.file_name());
        self.different = true;
    }

    /// Give it the name, if it's a good one. If not, that's said; or, if the
    /// person is already elsewhere, it keeps the old one.
    fn end_naming(&mut self, stay: bool) {
        self.check_name();
        let Over::Naming(naming) = &self.over else { return };
        if naming.fault.is_some() && stay {
            return;
        }
        let Over::Naming(naming) = std::mem::replace(&mut self.over, Over::None) else { return };
        // (What can't be shown as it is would be changed by looking at it.)
        if naming.fault.is_some() || naming.field.text() == shown(&naming.path) {
            return;
        }
        match files::rename(&naming.path, naming.field.text()) {
            Ok(path) => {
                self.look();
                self.choose_only(&path);
            }
            Err(error) => self.say(format!("“{}”: {}", shown(&naming.path), why(&error)), true, Vec::new()),
        }
    }

    fn open_menu(&mut self, at: (i32, i32)) {
        let trash = self.place == Place::Trash;
        let here = self.carried.as_ref().map(|(_, moving)| if *moving { Action::MoveHere } else { Action::CopyHere });
        let actions = match (self.chosen.len(), trash) {
            (0, true) if self.entries.is_empty() => return,
            (0, true) => vec![Some(Action::EmptyTrash)],
            (_, true) => vec![Some(Action::PutBack), None, Some(Action::Erase)],
            (0, false) => {
                let mut actions = vec![Some(Action::NewFolder)];
                actions.extend(here.map(Some));
                actions.extend([None, Some(Action::Hidden), Some(Action::Terminal)]);
                actions
            }
            (1, false) => vec![Some(Action::Open), Some(Action::Rename), None, Some(Action::Copy), Some(Action::Move), None, Some(Action::Trash)],
            _ => vec![Some(Action::Copy), Some(Action::Move), None, Some(Action::Trash)],
        };
        self.over = Over::Menu { at, actions, reached: None };
        self.different = true;
    }

    fn under(&self, x: i32, y: i32) -> Press {
        self.hits.iter().rev().find(|(area, _)| area.has(x, y)).map_or(Press::Nothing, |(_, press)| press.clone())
    }

    fn press(&mut self, x: i32, y: i32, right: bool) {
        (self.different, self.by_keys) = (true, false);
        let mut press = self.under(x, y);
        if let (Over::Naming(naming), Press::Field(area)) = (&mut self.over, &press) {
            naming.field.press(x - area.left, self.held & SHIFT != 0);
            self.in_field = Some(*area);
            return;
        }
        // Elsewhere, so the name is done. (That may move things.)
        if matches!(self.over, Over::Naming(_)) {
            let path = match press {
                Press::Thing(index) => self.entries.get(index).map(|entry| entry.path.clone()),
                _ => None,
            };
            self.end_naming(false);
            press = self.index(&path).filter(|_| self.note.is_none()).map_or(Press::Nothing, Press::Thing);
        }
        if matches!(press, Press::Thing(_) | Press::Empty | Press::Go(_)) && self.note.take().is_some() {
            self.different = true;
        }
        match press {
            Press::Thing(index) if index < self.entries.len() => {
                let path = self.entries[index].path.clone();
                if right {
                    if !self.chosen.contains(&path) {
                        self.choose_only(&path);
                    }
                    return self.open_menu((x, y));
                }
                let twice = self.last.take().is_some_and(|(last, when)| last == path && when.elapsed() < DOUBLE);
                if self.held & CONTROL != 0 {
                    if !self.chosen.remove(&path) {
                        self.chosen.insert(path.clone());
                    }
                    (self.at, self.from) = (Some(path.clone()), Some(path));
                } else if self.held & SHIFT != 0 {
                    self.choose_up_to(index);
                } else {
                    self.choose_only(&path);
                    if twice {
                        return self.act(Action::Open);
                    }
                    self.last = Some((path, Instant::now()));
                }
            }
            Press::Empty => {
                if self.held & (CONTROL | SHIFT) == 0 {
                    self.chosen.clear();
                }
                if right {
                    self.open_menu((x, y));
                }
            }
            Press::Away => self.over = Over::None,
            _ if right => {}
            Press::Go(place) => self.go(place),
            Press::Back => self.back(false),
            Press::On => self.back(true),
            Press::Grid(grid) => {
                self.grid = grid;
                let index = self.index(&self.at).unwrap_or(0);
                self.shift = self.layout().to_see(index, 0);
            }
            Press::Sort(by) => {
                // First the newest and the largest.
                self.backwards = if self.by == by { !self.backwards } else { by != By::Name };
                self.by = by;
                self.look();
            }
            Press::Scrollbar => {
                self.pulling = true;
                self.shift = self.layout().pulled(self.entries.len(), y);
            }
            Press::Do(action) => self.act(action),
            Press::Answer(index) => self.answer(index),
            _ => {}
        }
    }

    fn move_to(&mut self, x: i32, y: i32) {
        let before = self.mouse.map(|(x, y)| self.under(x, y));
        self.mouse = Some((x, y));
        if self.pulling {
            self.shift = self.layout().pulled(self.entries.len(), y);
            self.different = true;
        } else if let (Some(area), Over::Naming(naming)) = (self.in_field, &mut self.over) {
            naming.field.press(x - area.left, true);
            self.different = true;
        } else if before != Some(self.under(x, y)) {
            self.different = true;
            if let Over::Menu { reached, .. } = &mut self.over {
                *reached = None;
            }
        }
    }

    /// The keys that move, `by` so many.
    fn step(&mut self, by: isize) {
        if self.entries.is_empty() {
            return;
        }
        let last = self.entries.len() - 1;
        let index = match self.index(&self.at) {
            Some(index) => index.saturating_add_signed(by).min(last),
            None if by == isize::MAX => last,
            None => 0,
        };
        let path = self.entries[index].path.clone();
        if self.held & SHIFT != 0 {
            self.choose_up_to(index);
        } else {
            self.choose_only(&path);
        }
        self.shift = self.layout().to_see(index, self.shift);
    }

    /// Letters go to the next name that begins with them.
    fn find(&mut self, letter: char) {
        let (typed, when) = &mut self.typed;
        if !when.is_some_and(|when| when.elapsed() < Duration::from_secs(1)) {
            typed.clear();
        }
        typed.extend(letter.to_lowercase());
        *when = Some(Instant::now());
        let typed = typed.clone();
        let from = self.index(&self.at).map_or(0, |index| index + (typed.chars().count() == 1) as usize);
        let count = self.entries.len();
        let found = (0..count).map(|step| (from + step) % count).find(|&index| self.entries[index].name.to_lowercase().starts_with(&typed));
        if let Some(index) = found {
            self.choose_only(&self.entries[index].path.clone());
        }
    }

    /// What's to be asked of the window: to copy a text, or to paste one.
    fn key(&mut self, code: u32) -> Option<Did> {
        (self.different, self.by_keys) = (true, true);
        match &mut self.over {
            Over::Naming(naming) => {
                match code {
                    ESCAPE => self.over = Over::None,
                    ENTER | ENTER_TOO => self.end_naming(true),
                    TAB => self.end_naming(false),
                    _ => {
                        let did = naming.field.key(code, self.held);
                        if matches!(did, Did::Changed | Did::Cut(_)) {
                            self.check_name();
                        }
                        return Some(did);
                    }
                }
                return None;
            }
            Over::Menu { actions, reached, .. } => {
                let there: Vec<usize> = (0..actions.len()).filter(|&index| actions[index].is_some()).collect();
                let now = reached.and_then(|reached| there.iter().position(|&index| index == reached));
                match code {
                    DOWN | TAB => *reached = Some(there[now.map_or(0, |now| (now + 1) % there.len())]),
                    UP => *reached = Some(there[now.map_or(there.len() - 1, |now| (now + there.len() - 1) % there.len())]),
                    ENTER | ENTER_TOO => {
                        if let Some(action) = reached.and_then(|index| actions[index]) {
                            self.act(action);
                        }
                    }
                    ESCAPE | MENU => self.over = Over::None,
                    _ => {}
                }
                return None;
            }
            Over::Ask(question, reached) => {
                let count = question.answers().len();
                match code {
                    ESCAPE => self.answer(0),
                    ENTER | ENTER_TOO => {
                        let reached = *reached;
                        self.answer(reached);
                    }
                    RIGHT | TAB if self.held & SHIFT == 0 => *reached = (*reached + 1) % count,
                    LEFT | TAB => *reached = (*reached + count - 1) % count,
                    _ => {}
                }
                return None;
            }
            Over::None => {}
        }
        let (columns, page) = (self.layout().columns as isize, self.layout().page() as isize);
        if self.held & ALT != 0 {
            match code {
                LEFT => self.back(false),
                RIGHT => self.back(true),
                UP => self.up(),
                _ => {}
            }
            return None;
        }
        if self.held & CONTROL != 0 {
            match character(code, 0) {
                Some('a') => self.chosen = self.entries.iter().map(|entry| entry.path.clone()).collect(),
                Some('c') => self.act(Action::Copy),
                Some('x') => self.act(Action::Move),
                Some('v') if self.carried.is_some() => self.act(Action::CopyHere),
                Some('n') => self.act(Action::NewFolder),
                Some('h') => self.act(Action::Hidden),
                Some('z') if self.note.as_ref().is_some_and(|note| !note.undo.is_empty()) => self.act(Action::Undo),
                _ => {}
            }
            return None;
        }
        match code {
            UP => self.step(-columns),
            DOWN => self.step(columns),
            LEFT if self.grid => self.step(-1),
            RIGHT if self.grid => self.step(1),
            HOME => self.step(isize::MIN),
            END => self.step(isize::MAX),
            PAGE_UP => self.step(-page),
            PAGE_DOWN => self.step(page),
            ENTER | ENTER_TOO => self.act(Action::Open),
            BACKSPACE => self.up(),
            F2 => self.act(Action::Rename),
            F5 => self.look(),
            DELETE if self.place == Place::Trash => self.act(Action::Erase),
            DELETE => self.act(Action::Trash),
            MENU => {
                let place = self.index(&self.at).map(|index| self.layout().place(index, self.shift));
                let area = self.layout().area;
                self.open_menu(place.map_or((area.left + 24, area.top + 24), |place| (place.left + 40, place.top + 32)));
                self.key(DOWN);
            }
            ESCAPE => {
                // One thing after the other.
                if self.note.take().is_none() && self.carried.take().is_none() {
                    self.chosen.clear();
                }
            }
            _ => {
                if let Some(letter) = character(code, self.held) {
                    self.find(letter);
                }
            }
        }
        None
    }

    /// What has to be done now and then, and when it's time to look again.
    fn tick(&mut self) -> Duration {
        self.finish_job();
        self.started.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        if self.stale.is_some_and(|when| when.elapsed() >= SETTLE) {
            let settings = Settings::load();
            self.settings = settings;
            self.look();
        }
        if self.note.as_ref().is_some_and(|note| Instant::now() >= note.until) {
            (self.note, self.different) = (None, true);
        }
        let sticks = sticks();
        if sticks != self.sticks {
            self.sticks = sticks;
            self.look();
        }
        if let Some(job) = &self.job {
            // (It says how far it is.)
            self.different |= job.since.elapsed() >= SOON;
            return Duration::from_millis(if job.since.elapsed() < SOON { 20 } else { 150 });
        }
        if self.stale.is_some() { SETTLE } else { Duration::from_secs(2) }
    }
}

const ESCAPE: u32 = 1;
const BACKSPACE: u32 = 14;
const TAB: u32 = 15;
const ENTER: u32 = 28;
const ENTER_TOO: u32 = 96;
const F2: u32 = 60;
const F5: u32 = 63;
const HOME: u32 = 102;
const UP: u32 = 103;
const PAGE_UP: u32 = 104;
const LEFT: u32 = 105;
const RIGHT: u32 = 106;
const END: u32 = 107;
const DOWN: u32 = 108;
const PAGE_DOWN: u32 = 109;
const DELETE: u32 = 111;
const MENU: u32 = 127;

fn run() -> std::io::Result<()> {
    let place = std::env::args_os().nth(1).map_or(Ok(files::home()), fs::canonicalize)?;
    let mut window = Window::open("Equinox", WIDTH, HEIGHT)?;
    window.set_program("equinox");
    window.set_least(LEAST.0, LEAST.1);
    let mut equinox = Equinox::new(Place::Folder(place), window.picture.whole());
    loop {
        let patience = equinox.tick();
        if equinox.different && window.is_free() {
            equinox.different = false;
            equinox.hits = draw::draw(&equinox, &mut window.picture);
            window.show(equinox.whole);
        }
        window.watch(equinox.watcher.as_ref().map(|file| (file.as_raw_fd(), false)));
        match window.event(Some(patience))? {
            Some(Event::Size) => {
                equinox.whole = window.picture.whole();
                equinox.shift = equinox.shift.min(equinox.layout().most(equinox.entries.len()));
                equinox.different = true;
            }
            Some(Event::Pointer(x, y)) => equinox.move_to(x, y),
            Some(Event::Away) => (equinox.mouse, equinox.different) = (None, true),
            Some(Event::Button(code, down)) => {
                let right = code == RIGHT_BUTTON as u32;
                if !right && code != LEFT_BUTTON as u32 {
                    continue;
                }
                equinox.pressed = down && !right;
                equinox.different = true;
                if !down {
                    (equinox.pulling, equinox.in_field) = (false, None);
                } else if let Some((x, y)) = equinox.mouse {
                    equinox.press(x, y, right);
                }
            }
            Some(Event::Wheel(up)) => {
                if matches!(equinox.over, Over::None | Over::Naming(_)) {
                    let most = equinox.layout().most(equinox.entries.len());
                    equinox.shift = (equinox.shift - up.signum() * 60).clamp(0, most);
                    equinox.different = true;
                }
            }
            Some(Event::Key(code, true)) => match equinox.key(code) {
                Some(Did::Copy(text) | Did::Cut(text)) => window.copy(&text),
                Some(Did::Paste) => window.paste()?,
                _ => {}
            },
            Some(Event::Pasted) => {
                let text = window.pasted();
                if let Over::Naming(naming) = &mut equinox.over {
                    naming.field.insert(&text);
                    equinox.check_name();
                }
            }
            Some(Event::Held(held)) => equinox.held = held,
            Some(Event::File) => {
                if let Some(watcher) = &mut equinox.watcher {
                    while matches!(watcher.read(&mut [0; 4096]), Ok(1..)) {}
                }
                equinox.stale.get_or_insert_with(Instant::now);
            }
            Some(Event::Close) => break,
            Some(Event::Key(_, false) | Event::Front(_) | Event::Free) | None => {}
        }
    }
    // Nothing half done is left behind.
    if let Some(job) = equinox.job.take() {
        job.progress.stop.store(true, Relaxed);
        let _ = job.thread.join();
    }
    Ok(())
}

fn main() -> ExitCode {
    client::end("equinox", run())
}
