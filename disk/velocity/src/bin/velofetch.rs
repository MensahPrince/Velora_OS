//! velofetch: what this is, on what PC, and how it's doing, beside Velora's
//! sign. Everything is from files, by the names they have on Linux, so it
//! runs there too. What a PC doesn't have or tell is left out.
//!
//! `--from DIR` reads the files in a copy of them, for trying it out.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use velocity::sys;

const SIGN: [&str; 10] = [
    "██▄              ▄██",
    "▀███            ███▀",
    " ▀███          ███▀ ",
    "  ▀███        ███▀  ",
    "   ▀███      ███▀   ",
    "    ▀███    ███▀    ",
    "     ▀███  ███▀     ",
    "      ▀██████▀      ",
    "       ▀████▀       ",
    "         ▀▀         ",
];
const SIGN_WIDTH: usize = 20;
const GAP: usize = 3;
/// Of the sign, from the top.
const SHADES: [&str; 10] = ["96", "96", "96", "36", "36", "36", "94", "94", "34", "34"];
const LABEL: &str = "1;36";

struct Facts {
    root: PathBuf,
}

impl Facts {
    fn read(&self, path: &str) -> Option<String> {
        let bytes = fs::read(self.root.join(path)).ok()?;
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    fn number(&self, path: &str) -> Option<u64> {
        self.read(path)?.parse().ok()
    }

    /// The value after `name`, in a file of names and values.
    fn field(&self, path: &str, name: &str) -> Option<String> {
        self.read(path)?.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.trim_start();
            Some(rest.strip_prefix([':', '='])?.trim().trim_matches('"').to_string())
        }).filter(|value| !value.is_empty())
    }

    fn system(&self) -> String {
        let version = self.read("proc/version").unwrap_or_default();
        let words: Vec<&str> = version.split_whitespace().collect();
        let name = match words[..] {
            ["Velora", "OS", "version", number, ..] => format!("Velora OS {number}"),
            _ => self.field("etc/os-release", "PRETTY_NAME").unwrap_or("unknown".to_string()),
        };
        format!("{name} {}", std::env::consts::ARCH)
    }

    /// Many makers leave in what they were meant to fill in.
    fn about_pc(&self, name: &str) -> Option<String> {
        const NOTHING: [&str; 12] = [
            "to be filled", "default string", "system product name", "system manufacturer", "system version", "not specified",
            "not applicable", "undefined", "invalid", "o.e.m.", "unknown", "type1productconfigid",
        ];
        let text = self.read(&format!("sys/class/dmi/id/{name}"))?;
        let small = text.to_lowercase();
        let real = small.chars().any(|c| c.is_alphanumeric() && c != '0') && small != "none" && small != "n/a" && small != "oem";
        (real && !NOTHING.iter().any(|nothing| small.contains(nothing))).then_some(text)
    }

    fn pc(&self) -> Option<String> {
        let maker = self.about_pc("sys_vendor");
        // Lenovo has a number for a name, and the name elsewhere.
        let lenovo = maker.as_deref().is_some_and(|maker| maker.eq_ignore_ascii_case("lenovo"));
        let model = lenovo.then(|| self.about_pc("product_version")).flatten().or_else(|| self.about_pc("product_name"));
        // One that was put together by hand is known by its board.
        let (maker, model) = match model {
            Some(model) => (maker, model),
            None => (self.about_pc("board_vendor").or(maker), self.about_pc("board_name")?),
        };
        Some(match maker {
            Some(maker) if !model.to_lowercase().starts_with(&maker.to_lowercase()) => format!("{maker} {model}"),
            _ => model,
        })
    }

    fn uptime(&self) -> Option<String> {
        let seconds: f64 = self.read("proc/uptime")?.split_whitespace().next()?.parse().ok()?;
        let minutes = seconds as u64 / 60;
        let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
        let parts = [(days, "day"), (hours, "hour"), (minutes, "minute")];
        let text: Vec<String> = parts.iter().filter(|(count, _)| *count > 0).map(|(count, what)| format!("{count} {what}{}", if *count == 1 { "" } else { "s" })).collect();
        Some(if text.is_empty() { "less than a minute".to_string() } else { text.join(", ") })
    }

    fn processor(&self) -> Option<String> {
        let name = self.field("proc/cpuinfo", "model name")?;
        let name = name.replace("(R)", "").replace("(TM)", "").replace("(tm)", "").replace(" CPU", "");
        let name = name.split(" @").next().unwrap_or(&name).split_whitespace().collect::<Vec<_>>().join(" ");
        let cores = self.read("proc/cpuinfo")?.lines().filter(|line| line.starts_with("processor")).count();
        Some(format!("{name} ({cores} core{})", if cores == 1 { "" } else { "s" }))
    }

    fn memory(&self) -> Option<String> {
        let size = |name| -> Option<u64> { Some(self.field("proc/meminfo", name)?.split_whitespace().next()?.parse::<u64>().ok()? * 1024) };
        let total = size("MemTotal")?;
        Some(used(total.saturating_sub(size("MemAvailable")?), total))
    }

    fn screen(&self) -> Option<String> {
        let size = self.read("sys/class/graphics/fb0/virtual_size")?;
        let (width, height) = size.split_once(',')?;
        Some(format!("{width} x {height}"))
    }

    fn batteries(&self) -> Vec<String> {
        const PLACE: &str = "sys/class/power_supply";
        let mut names: Vec<String> = fs::read_dir(self.root.join(PLACE)).into_iter().flatten().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names.iter().filter_map(|name| {
            let place = format!("{PLACE}/{name}");
            // (A wireless mouse's is another matter.)
            if self.read(&format!("{place}/type"))? != "Battery" || self.read(&format!("{place}/scope")).is_some_and(|scope| scope == "Device") {
                return None;
            }
            self.battery(&place)
        }).collect()
    }

    fn battery(&self, place: &str) -> Option<String> {
        let percent = self.number(&format!("{place}/capacity"))?;
        let status = self.read(&format!("{place}/status")).unwrap_or_default().to_lowercase();
        let number = |names: [&str; 2]| names.iter().find_map(|name| self.number(&format!("{place}/{name}")));
        let (now, full, rate) = (number(["energy_now", "charge_now"]), number(["energy_full", "charge_full"]), number(["power_now", "current_now"]));
        let time = match (now, full, rate, status.as_str()) {
            (Some(now), _, Some(rate), "discharging") if rate > 0 => hours(now, rate).map(|time| format!(", {time} left")),
            (Some(now), Some(full), Some(rate), "charging") if rate > 0 => hours(full.saturating_sub(now), rate).map(|time| format!(", full in {time}")),
            _ => None,
        };
        let status = if status.is_empty() || status == "unknown" { String::new() } else { format!(" ({status}{})", time.unwrap_or_default()) };
        Some(format!("{percent}%{status}"))
    }

    /// The name of a process, and which it was started by.
    fn process(&self, id: u32) -> Option<(String, u32)> {
        // "ID (NAME) STATE PARENT ...", and the name may have anything in it.
        let line = self.read(&format!("proc/{id}/stat"))?;
        let (name, rest) = (line.get(line.find('(')? + 1..line.rfind(')')?)?, line.get(line.rfind(')')? + 1..)?);
        Some((name.to_string(), rest.split_whitespace().nth(1)?.parse().ok()?))
    }

    fn shell(&self) -> Option<String> {
        let (name, _) = self.process(std::os::unix::process::parent_id())?;
        Some(name.trim_start_matches('-').to_string())
    }
}

/// `amount` at `rate` an hour. None if that's too long to be true.
fn hours(amount: u64, rate: u64) -> Option<String> {
    let minutes = amount.checked_mul(60)? / rate;
    (minutes < 100 * 60).then(|| if minutes < 60 { format!("{minutes} min") } else { format!("{} h {:02} min", minutes / 60, minutes % 60) })
}

fn size(bytes: u64) -> String {
    const MIB: f64 = 1048576.0;
    let bytes = bytes as f64;
    if bytes < 1024.0 * MIB { format!("{:.0} MiB", bytes / MIB) } else { format!("{:.1} GiB", bytes / 1024.0 / MIB) }
}

fn used(used: u64, total: u64) -> String {
    format!("{} of {} ({}%)", size(used), size(total), (used * 100).checked_div(total).unwrap_or(0))
}

/// This PC's address on its network. (Nothing is sent: it's only asked which
/// way it would go.)
fn address() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("1.1.1.1:53").ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_unspecified() && !address.is_loopback()).then(|| address.to_string())
}

fn terminal() -> Option<String> {
    let named = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    if named("TMUX").is_some() {
        return Some("tmux".to_string());
    }
    named("TERM_PROGRAM").or_else(|| {
        let place = fs::read_link("/proc/self/fd/0").ok()?.to_string_lossy().into_owned();
        place.starts_with("/dev/").then_some(place)
    })
}

/// What's written about the PC may have anything in it.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn show(facts: &Facts, colours: bool, width: usize) -> String {
    let coloured = |how: &str, text: &str| if colours { format!("\x1b[{how}m{text}\x1b[0m") } else { text.to_string() };
    let disk = sys::space(Path::new("/")).filter(|(_, total)| *total > 0).map(|(free, total)| used(total - free.min(total), total));
    let mut list: Vec<(&str, Option<String>)> = vec![
        ("System", Some(facts.system())),
        ("PC", facts.pc()),
        ("Up for", facts.uptime()),
        ("Shell", facts.shell()),
        ("Terminal", terminal()),
        ("Screen", facts.screen()),
        ("Processor", facts.processor()),
        ("Memory", facts.memory()),
        ("Disk", disk),
        ("Address", address()),
    ];
    list.extend(facts.batteries().into_iter().map(|battery| ("Battery", Some(battery))));
    let user = std::env::var("USER").ok().filter(|name| !name.is_empty()).unwrap_or("root".to_string());
    let host = facts.read("proc/sys/kernel/hostname").or_else(sys::host).unwrap_or("velora".to_string());
    let title = plain(&format!("{user}@{host}"));

    // Without the sign, if there's hardly room for the words.
    let beside = width >= SIGN_WIDTH + GAP + 40;
    let room = if beside { width - SIGN_WIDTH - GAP } else { width };
    let cut = |text: &str, room: usize| text.chars().take(room).collect::<String>();
    let mut lines = vec![coloured("1;96", &cut(&title, room)), coloured("90", &"─".repeat(title.chars().count().min(room)))];
    const LABELS: usize = 11;
    for (label, value) in list {
        let Some(value) = value else { continue };
        lines.push(coloured(LABEL, &cut(&format!("{label:<LABELS$}"), room)) + &cut(&plain(&value), room.saturating_sub(LABELS)));
    }
    if colours && room >= 24 {
        lines.push(String::new());
        for first in [40, 100] {
            lines.push((first..first + 8).map(|colour| format!("\x1b[{colour}m   ")).collect::<String>() + "\x1b[0m");
        }
    }
    let mut all = String::from("\n");
    for at in 0..if beside { lines.len().max(SIGN.len()) } else { lines.len() } {
        let mut line = String::new();
        if beside {
            line += &SIGN.get(at).map_or(" ".repeat(SIGN_WIDTH), |part| coloured(SHADES[at], part));
            line += &" ".repeat(GAP);
        }
        line += lines.get(at).map_or("", String::as_str);
        all += line.trim_end();
        all.push('\n');
    }
    all.push('\n');
    all
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let root = match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => PathBuf::from("/"),
        ["--from", place] => PathBuf::from(place),
        _ => {
            eprintln!("usage: velofetch\nShows what system this is, on what PC, and how its battery is.");
            return ExitCode::from(2);
        }
    };
    let mut out = io::stdout();
    let colours = out.is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    let width = sys::columns(&out).filter(|width| *width > 0).unwrap_or(80);
    match out.write_all(show(&Facts { root }, colours, width).as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
