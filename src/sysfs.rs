// ============================================================
// sysfs.rs
// The little of /sys that there is: a file for each fact about the PC, by the
// paths and in the form that Linux has them. Made up when they're looked at,
// as /proc (procfs.rs).
//
//   /sys/class/power_supply/BAT0/   the battery (battery.rs)
//   /sys/class/power_supply/AC/     the mains
//   /sys/class/dmi/id/              what the PC is called (smbios.rs)
//   /sys/class/graphics/fb0/        the screen's size
//
// Linux's have links to the devices they're about. Here they're plain
// directories.
// ============================================================

use crate::aml::battery::percent;
use crate::battery::{self, Battery, Mains};
use crate::fs::DirEntry;
use crate::procfs::{dir_entry, file_entry, Node};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Every file there is, without the /sys, and what's in it.
fn files() -> Vec<(String, String)> {
    let (batteries, mains) = battery::all();
    let mut files = Vec::new();
    let mut directory = |path: String, facts: Vec<(&str, String)>| {
        files.extend(facts.into_iter().map(|(name, value)| (format!("{path}/{name}"), value + "\n")));
    };
    for one in &batteries {
        directory(format!("class/power_supply/{}", one.name), with_summary(&one.name, "Battery", of_battery(one)));
    }
    for one in &mains {
        directory(format!("class/power_supply/{}", one.name), with_summary(&one.name, "Mains", of_mains(one)));
    }
    directory(String::from("class/dmi/id"), crate::smbios::all().iter().map(|(name, value)| (*name, value.clone())).collect());
    if let Some(screen) = crate::vga_buffer::framebuffer() {
        let (width, height) = screen.size();
        directory(String::from("class/graphics/fb0"), Vec::from([("name", String::from("velora")), ("virtual_size", format!("{width},{height}"))]));
    }
    files
}

fn of_mains(mains: &Mains) -> Vec<(&'static str, String)> {
    Vec::from([("online", (mains.on as u8).to_string())])
}

fn of_battery(battery: &Battery) -> Vec<(&'static str, String)> {
    let Battery { about, state, .. } = battery;
    let percent = percent(about, state);
    let status = match (state.charging, state.discharging, percent) {
        (true, ..) => "Charging",
        (_, true, _) => "Discharging",
        (.., Some(100)) => "Full",
        _ => "Not charging",
    };
    let mut facts = Vec::from([("status", String::from(status)), ("present", String::from("1"))]);
    // (In millionths there, and in thousandths here.)
    let names = if about.watts { ["energy_full_design", "energy_full", "energy_now", "power_now"] } else { ["charge_full_design", "charge_full", "charge_now", "current_now"] };
    let numbers = [
        (names[0], about.designed),
        (names[1], about.full),
        (names[2], state.left),
        (names[3], state.rate),
        ("voltage_min_design", about.voltage),
        ("voltage_now", state.voltage),
    ];
    facts.extend(numbers.into_iter().filter_map(|(name, value)| Some((name, (value? * 1000).to_string()))));
    facts.push(("cycle_count", about.cycles.unwrap_or(0).to_string()));
    facts.extend(percent.map(|percent| ("capacity", percent.to_string())));
    let kind = match about.kind.to_ascii_uppercase().as_str() {
        "LION" | "LI-ION" | "LIION" => "Li-ion",
        "LIP" | "LIPO" | "LI-POLY" | "LIP0" => "Li-poly",
        "NIMH" => "NiMH",
        _ => "Unknown",
    };
    facts.push(("technology", String::from(kind)));
    facts.push(("model_name", about.model.clone()));
    facts.push(("manufacturer", about.maker.clone()));
    facts
}

/// With its kind, and `uevent`, which has everything.
fn with_summary(name: &str, kind: &str, mut facts: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
    facts.insert(0, ("type", String::from(kind)));
    let mut all = format!("DEVTYPE=power_supply\nPOWER_SUPPLY_NAME={name}");
    for (name, value) in &facts {
        all += &format!("\nPOWER_SUPPLY_{}={value}", name.to_ascii_uppercase());
    }
    facts.push(("uevent", all));
    facts
}

pub fn lookup(path: &str) -> Option<Node> {
    find(&files(), path.trim_matches('/'))
}

pub fn find(files: &[(String, String)], path: &str) -> Option<Node> {
    if let Some((_, value)) = files.iter().find(|(name, _)| name == path) {
        return Some(Node::File(value.as_bytes().to_vec()));
    }
    let mut entries: Vec<DirEntry> = Vec::new();
    for (name, _) in files {
        let rest = if path.is_empty() { Some(name.as_str()) } else { name.strip_prefix(path).and_then(|rest| rest.strip_prefix('/')) };
        let Some(rest) = rest else { continue };
        let (first, more) = rest.split_once('/').map_or((rest, false), |(first, _)| (first, true));
        if !entries.iter().any(|entry| entry.name == first) {
            entries.push(if more { dir_entry(first) } else { file_entry(first) });
        }
    }
    (!entries.is_empty() || path.is_empty()).then_some(Node::Dir(entries))
}
