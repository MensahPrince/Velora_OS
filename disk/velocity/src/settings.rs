//! What can be chosen about the desktop. It's kept in a file with a line for
//! each: `settings` writes it, and the desktop sees that and follows.

use std::path::PathBuf;
use std::{fs, io};

/// The backgrounds and the accent colours, by the names in the file.
pub const BACKGROUNDS: [&str; 6] = ["evening", "night", "dawn", "forest", "ember", "graphite"];
/// (Each has a shade for light and one for dark.)
pub const ACCENTS: [(&str, u32, u32); 6] = [
    ("cyan", 0x0E7489, 0x4FC3D9),
    ("blue", 0x2868C8, 0x6CB2FF),
    ("violet", 0x7259B0, 0xB09AFA),
    ("pink", 0xB0426F, 0xF58CC2),
    ("orange", 0x9C5717, 0xF5A55A),
    ("green", 0x2B7541, 0x5FDD8C),
];
/// The time zones there are, in minutes east of Greenwich.
pub const FARTHEST_WEST: i32 = -12 * 60;
pub const FARTHEST_EAST: i32 = 14 * 60;

/// How large the dock is.
pub const DOCKS: [&str; 3] = ["small", "medium", "large"];
/// How little there can be of the colour of the islands, the dock and the
/// menu, in hundredths. With less, what's on them couldn't be read.
pub const LEAST_SOLID: u8 = 70;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settings {
    pub dark: bool,
    /// Which of the lists above.
    pub background: usize,
    pub accent: usize,
    /// The clock says 2:05 PM, not 14:05.
    pub twelve_hours: bool,
    /// How many minutes this place's time is ahead of Greenwich's.
    pub zone: i32,
    /// How much of what's behind them the islands, the dock and the menu hide,
    /// in hundredths.
    pub solid: u8,
    pub dock: usize,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { dark: false, background: 0, accent: 0, twelve_hours: false, zone: 0, solid: 90, dock: 1 }
    }
}

/// Where the file is.
pub fn place() -> PathBuf {
    std::env::var_os("VELOCITY_SETTINGS").filter(|place| !place.is_empty()).map_or("/etc/velocity/settings".into(), PathBuf::from)
}

impl Settings {
    /// What isn't there, or makes no sense, is as if nobody had chosen.
    pub fn read(text: &str) -> Settings {
        let mut settings = Settings::default();
        for (name, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let value = value.trim();
            match name.trim() {
                "look" => settings.dark = value == "dark",
                "background" => settings.background = BACKGROUNDS.iter().position(|name| *name == value).unwrap_or(0),
                "accent" => settings.accent = ACCENTS.iter().position(|(name, ..)| *name == value).unwrap_or(0),
                "clock" => settings.twelve_hours = value == "12",
                "zone" => settings.zone = value.parse().unwrap_or(0).clamp(FARTHEST_WEST, FARTHEST_EAST),
                "solid" => settings.solid = value.parse().unwrap_or(settings.solid).clamp(LEAST_SOLID, 100),
                "dock" => settings.dock = DOCKS.iter().position(|name| *name == value).unwrap_or(settings.dock),
                _ => {}
            }
        }
        settings
    }

    pub fn text(&self) -> String {
        format!(
            "look = {}\nbackground = {}\naccent = {}\nclock = {}\nzone = {}\nsolid = {}\ndock = {}\n",
            if self.dark { "dark" } else { "light" }, BACKGROUNDS[self.background], ACCENTS[self.accent].0, if self.twelve_hours { 12 } else { 24 }, self.zone, self.solid, DOCKS[self.dock]
        )
    }

    pub fn load() -> Settings {
        fs::read_to_string(place()).map(|text| Settings::read(&text)).unwrap_or_default()
    }

    /// Whole or not at all: the desktop may look at any time.
    pub fn save(&self) -> io::Result<()> {
        let place = place();
        let new = place.with_extension("new");
        if let Some(directory) = place.parent() {
            fs::create_dir_all(directory)?;
        }
        fs::write(&new, self.text())?;
        fs::rename(&new, &place)
    }
}

#[test]
fn there_and_back() {
    let some = Settings { dark: true, background: 3, accent: 2, twelve_hours: true, zone: -210, solid: 75, dock: 2 };
    assert_eq!(Settings::read(&some.text()), some);
    assert_eq!(Settings::read("background=none\nzone = 99999\nclock\n=\nsolid = 3\ndock = 7\naccent = \u{1F600}"), Settings { zone: FARTHEST_EAST, solid: LEAST_SOLID, ..Settings::default() });
}
