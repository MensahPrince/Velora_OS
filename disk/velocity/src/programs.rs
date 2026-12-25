//! The programs that can be started from the desktop: each has a file that
//! ends in `.desktop` and tells of it, as on Linux (freedesktop.org's "Desktop
//! Entry Specification"), so those of Linux programs count too.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::apps;

const PLACES: [&str; 2] = ["/usr/share/applications", "/usr/local/share/applications"];
/// Where something changes when there's a program more or less.
pub const WATCHED: [&str; 3] = [PLACES[0], PLACES[1], apps::APPS];
const TERMINAL: &str = "/bin/terminal";

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Program {
    pub name: String,
    /// The program, and what it's told.
    pub words: Vec<String>,
    /// What its windows go by: the program's name, or its own if it's in a
    /// terminal.
    pub known_as: String,
    /// The name of its file, which is what they should go by on Linux.
    pub file: String,
    /// Its icon's name: see `icon`.
    pub icon: String,
}

impl Program {
    /// Whether windows that go by `name` are its own.
    pub fn is_known_as(&self, name: &str) -> bool {
        !name.is_empty() && (self.known_as == name || self.file == name)
    }
}

/// All that are there, by name.
pub fn find() -> Vec<Program> {
    let mut programs = find_in("", &is_there);
    // Those from elsewhere (`apps`), each of which it starts in its own place.
    for mut program in find_in(apps::ALPINE, &|program| apps::find(program).is_some()) {
        // (Behind the terminal it's in, if it is.)
        let at = if program.words[0] == TERMINAL { 3 } else { 0 };
        program.words.splice(at..at, [apps::PROGRAM, "run"].map(String::from));
        programs.push(program);
    }
    programs.sort_by_key(|program| program.name.to_lowercase());
    programs
}

fn find_in(root: &str, is_there: &dyn Fn(&str) -> bool) -> Vec<Program> {
    let files = PLACES.iter().filter_map(|place| fs::read_dir(format!("{root}{place}")).ok()).flatten().flatten().map(|entry| entry.path());
    files
        .filter(|path| path.extension().is_some_and(|end| end == "desktop"))
        .filter_map(|path| Some(Program { file: path.file_stem()?.to_string_lossy().into_owned(), ..read(&fs::read_to_string(&path).ok()?, is_there)? }))
        .collect()
}

fn is_there(program: &str) -> bool {
    let runs = |path: &Path| fs::metadata(path).is_ok_and(|about| about.is_file() && about.permissions().mode() & 0o111 != 0);
    if program.contains('/') {
        return runs(Path::new(program));
    }
    let path = std::env::var_os("PATH").unwrap_or("/bin:/usr/bin".into());
    std::env::split_paths(&path).any(|place| runs(&place.join(program)))
}

fn read(text: &str, is_there: &dyn Fn(&str) -> bool) -> Option<Program> {
    // (Other parts of the file are about something else.)
    let lines = text.lines().skip_while(|line| line.trim() != "[Desktop Entry]").skip(1).take_while(|line| !line.starts_with('['));
    let facts: Vec<(&str, &str)> = lines.filter_map(|line| line.split_once('=')).map(|(name, value)| (name.trim(), value.trim())).collect();
    let fact = |wanted: &str| facts.iter().find(|(name, _)| *name == wanted).map(|(_, value)| *value);
    let yes = |name: &str| fact(name) == Some("true");
    if fact("Type") != Some("Application") || yes("NoDisplay") || yes("Hidden") {
        return None;
    }
    let mut words = words(fact("Exec")?)?;
    if !is_there(words.first()?) || !fact("TryExec").is_none_or(is_there) {
        return None;
    }
    let name: String = fact("Name")?.chars().filter(|character| !character.is_control()).take(60).collect();
    let mut known_as = words[0].rsplit('/').next().unwrap_or("").to_string();
    if yes("Terminal") {
        known_as = name.clone();
        words.splice(..0, [TERMINAL, "--name", &name].map(String::from));
    }
    (!name.is_empty()).then_some(Program { name, words, known_as, file: String::new(), icon: fact("Icon").unwrap_or_default().to_string() })
}

/// The words of a command. Those with spaces are in quotes, in which some
/// characters have a backslash before them. `%f` and the like stand for files
/// to open, of which there are none.
fn words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = false;
    let mut rest = command.chars();
    while let Some(character) = rest.next() {
        match character {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            '\\' if quoted => word.get_or_insert_default().push(rest.next()?),
            ' ' | '\t' if !quoted => words.extend(word.take()),
            '%' => {
                if rest.next()? == '%' {
                    word.get_or_insert_default().push('%');
                }
            }
            character => word.get_or_insert_default().push(character),
        }
    }
    words.extend(word);
    (!quoted).then_some(words)
}

#[test]
fn reads_what_files_tell() {
    let all = |_: &str| true;
    let text = "# a comment\n[Other]\nName=No\n[Desktop Entry]\nType=Application\nName = Notes\nName[de]=Notizen\nExec=/bin/vi \"a \\\"b\\\" c\" %F 100%%\nTerminal=true\nIcon=pen\n[Desktop Action New]\nExec=no\n";
    let found = read(text, &all).unwrap();
    assert_eq!((found.name.as_str(), found.words.join("|").as_str(), found.known_as.as_str()), ("Notes", "/bin/terminal|--name|Notes|/bin/vi|a \"b\" c|100%", "Notes"));
    assert_eq!(read(&text.replace("Terminal", "Other"), &all).unwrap().known_as, "vi");
    assert_eq!(found.icon, "pen");
    assert_eq!(read(text, &|_| false), None);
    assert_eq!(read(&text.replace("Terminal", "NoDisplay"), &all), None);
    for bad in ["", "Exec=", "Exec=\"open", "Exec=%", "Exec=\"\\"] {
        assert_eq!(read(&format!("[Desktop Entry]\nType=Application\nName=x\n{bad}"), &all), None, "{bad}");
    }
}

#[test]
fn finds_those_of_a_root() {
    let root = std::env::temp_dir().join(format!("velora-programs-{}", std::process::id()));
    let place = root.join("usr/share/applications");
    fs::create_dir_all(&place).unwrap();
    let entry = |program: &str| format!("[Desktop Entry]\nType=Application\nName=Sums\nExec={program}\n");
    fs::write(place.join("org.sums.Sums.desktop"), entry("sums")).unwrap();
    fs::write(place.join("gone.desktop"), entry("gone")).unwrap();
    fs::write(place.join("notes.txt"), entry("sums")).unwrap();
    let found = find_in(root.to_str().unwrap(), &|program| program == "sums");
    fs::remove_dir_all(&root).unwrap();
    assert_eq!(found.len(), 1);
    assert!(["sums", "org.sums.Sums"].iter().all(|name| found[0].is_known_as(name)) && !found[0].is_known_as(""));
}
