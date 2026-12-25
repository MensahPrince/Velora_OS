// ============================================================
// battery.rs
// The battery and the mains: whether there are any, and how they are. The
// firmware knows, and its programs tell (aml/battery.rs), mostly by asking
// the embedded controller (ec.rs). One thread asks every few seconds; what it
// was told last is in /sys/class/power_supply (sysfs.rs), as on Linux. See
// battery.md.
// ============================================================

use crate::aml::battery::{self, About, State};
use crate::aml::resources::{self, Resource};
use crate::aml::{Node, Programs, Value};
use crate::board::{self, Board};
use crate::scheduler::{self, Wait};
use crate::time::uptime_nanos;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

const SECOND: u64 = 1_000_000_000;
const EVERY: u64 = 5 * SECOND;
/// If there's such a file, the firmware isn't asked.
const LEAVE_ALONE: &str = "/etc/no-battery";

#[derive(Clone)]
pub struct Battery {
    pub name: String,
    pub about: About,
    pub state: State,
}

#[derive(Clone)]
pub struct Mains {
    pub name: String,
    pub on: bool,
}

struct Known {
    batteries: Vec<Battery>,
    mains: Vec<Mains>,
}

static KNOWN: Mutex<Known> = Mutex::new(Known { batteries: Vec::new(), mains: Vec::new() });

pub fn all() -> (Vec<Battery>, Vec<Mains>) {
    without_interrupts(|| {
        let known = KNOWN.lock();
        (known.batteries.clone(), known.mains.clone())
    })
}

/// Look for them. Once, at boot, when the files are there.
pub fn init() {
    if crate::fs::read_file(LEAVE_ALONE).is_some() {
        crate::serial_println!("[power] left alone, because there's {}", LEAVE_ALONE);
    } else {
        scheduler::spawn_with_stack(run, board::ROOM);
    }
}

/// As Linux calls it: by the firmware's name, without the underscores that
/// fill it up.
fn name(programs: &Programs<Board>, node: Node) -> String {
    let path = programs.path(node);
    String::from(path.rsplit(['.', '\\']).next().unwrap_or("").trim_end_matches('_'))
}

/// Get the embedded controller going, and tell the firmware's programs that
/// they can use it now: till then many don't try.
fn start_controller(programs: &mut Programs<Board>, started: &mut Vec<Node>) {
    // (Tables made for several models may tell of several.)
    let devices = programs.devices();
    let Some(device) = devices.into_iter().find(|&device| {
        [b"_HID", b"_CID"].iter().any(|name| programs.is_a(device, name, "PNP0C09")) && board::start(programs, started, device)
    }) else { return };
    let uses = programs.bytes(device, b"_CRS").unwrap_or_default();
    let mut ports = resources::read(&uses).into_iter().filter_map(|resource| match resource {
        Resource::Port(port) => Some(port),
        _ => None,
    });
    // (These are the usual ones.)
    let (data, command) = (ports.next().unwrap_or(0x62), ports.next().unwrap_or(0x66));
    programs.machine.connect(data, command);
    const EMBEDDED: u64 = 3;
    const HERE: u64 = 1;
    if let Some(Err(why)) = programs.ask(device, b"_REG", &[Value::Integer(EMBEDDED), Value::Integer(HERE)]) {
        crate::serial_println!("[power] {}", why);
    }
    crate::serial_println!("[power] {}: an embedded controller, at ports {:#x} and {:#x}", programs.path(device), data, command);
}

/// One that the firmware tells of.
struct Asked {
    node: Node,
    name: String,
    about: Option<About>,
    /// The last complaint, which is made only once.
    trouble: String,
}

impl Asked {
    fn ask(&mut self, programs: &mut Programs<Board>, again: bool) -> Option<Battery> {
        const PRESENT: u64 = 1 << 4;
        // (Without the method it's there.)
        let there = programs.own(self.node, b"_STA").is_none() || programs.number(self.node, b"_STA").unwrap_or(0) & PRESENT != 0;
        if !there {
            if self.about.take().is_some() {
                crate::serial_println!("[power] {} has gone", self.name);
            }
            return None;
        }
        let new = self.about.is_none();
        // (It may not have been ready to tell.)
        let unknown = self.about.as_ref().is_none_or(|about| about.full.unwrap_or(0) == 0);
        if (unknown || again) && let Err(why) = battery::about(programs, self.node).map(|about| self.about = Some(about)) {
            self.complain(why);
        }
        let about = self.about.clone()?;
        match battery::state(programs, self.node, &about) {
            Ok(state) => {
                if new {
                    crate::serial_println!("[power] {}: a battery, {} {}, {}% full", self.name, about.maker, about.model, battery::percent(&about, &state).unwrap_or(0));
                }
                self.trouble.clear();
                Some(Battery { name: self.name.clone(), about, state })
            }
            Err(why) => {
                self.complain(why);
                None
            }
        }
    }

    fn complain(&mut self, why: String) {
        if self.trouble != why {
            crate::serial_println!("[power] {}: {}", self.name, why);
            self.trouble = why;
        }
    }
}

fn run() -> ! {
    scheduler::set_current_name(b"power");
    // The touchpads' thread asks the firmware too: one at a time.
    let mut firmware = Some(board::take_turn());
    let Some(mut programs) = board::programs("[power]") else { scheduler::exit_current_thread() };
    let mut find = |kind: &str| -> Vec<Node> {
        programs.devices().into_iter().filter(|&device| programs.is_a(device, b"_HID", kind)).collect()
    };
    let (batteries, mains) = (find("PNP0C0A"), find("ACPI0003"));
    // (Most PCs that stay on a desk tell of neither, or only of the mains.)
    if batteries.is_empty() {
        crate::serial_println!("[power] no battery");
        drop((programs, firmware));
        scheduler::exit_current_thread();
    }
    let mut started = Vec::new();
    start_controller(&mut programs, &mut started);
    let mut found: Vec<Asked> = Vec::new();
    for node in batteries {
        // (A place for a battery that's empty counts. Tables also tell of
        // places that this model doesn't have.)
        if board::start(&mut programs, &mut started, node) || programs.number(node, b"_STA").is_some_and(|state| state & 8 != 0) {
            found.push(Asked { node, name: name(&programs, node), about: None, trouble: String::new() });
        }
    }
    let mut batteries = found;
    let mains: Vec<(Node, String)> = mains.into_iter().map(|node| (node, name(&programs, node))).collect();
    if batteries.is_empty() {
        crate::serial_println!("[power] no battery");
        drop((programs, firmware));
        scheduler::exit_current_thread();
    }
    let mut round = 0u32;
    loop {
        // What it holds when it's full changes with time.
        let again = round.is_multiple_of(60);
        let found: Vec<Battery> = batteries.iter_mut().filter_map(|battery| battery.ask(&mut programs, again)).collect();
        let on = mains.iter().filter_map(|(node, name)| {
            let on = programs.number(*node, b"_PSR")? & 1 != 0;
            Some(Mains { name: name.clone(), on })
        }).collect();
        let new = Known { batteries: found, mains: on };
        let old = without_interrupts(|| core::mem::replace(&mut *KNOWN.lock(), new));
        drop((old, firmware.take()));
        round += 1;
        let next = uptime_nanos() + EVERY;
        while uptime_nanos() < next {
            Wait::new(&[], Some(next)).sleep();
        }
        firmware = Some(board::take_turn());
    }
}
