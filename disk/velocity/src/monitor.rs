//! What the desktop's islands say: how busy this PC is, how full its battery,
//! and whether it's on Wi-Fi. All from files, by the names they have on Linux,
//! so it works there too. What a PC doesn't have or tell is left out.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::sys;

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Status {
    pub clock: String,
    /// How full it is, in hundredths, and whether it's being charged or is on
    /// the mains.
    pub battery: Option<(u32, bool)>,
    /// Whether it's connected, if there's Wi-Fi at all.
    pub wifi: Option<bool>,
    /// How much of each is in use, in hundredths.
    pub processor: Option<u32>,
    pub memory: Option<u32>,
    pub disk: Option<u32>,
    /// Bytes in a second, both ways.
    pub network: Option<u64>,
}

/// How often it looks: at what's always changing, and at the rest.
const OFTEN: Duration = Duration::from_secs(2);
const SELDOM: Duration = Duration::from_secs(6);

/// It keeps what it saw last: some files only say how much there was in all.
#[derive(Default)]
pub struct Monitor {
    often: Option<Instant>,
    seldom: Option<Instant>,
    /// The time that the processor was busy, and all of it.
    processor: Option<(u64, u64)>,
    network: Option<(Instant, u64)>,
}

impl Monitor {
    /// Bring `status` up to date, if it's time to. (Not the clock.)
    pub fn look(&mut self, status: &mut Status) {
        let is_time = |last: &mut Option<Instant>, pause: Duration| {
            let due = last.is_none_or(|when| when.elapsed() >= pause);
            if due {
                *last = Some(Instant::now());
            }
            due
        };
        let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
        if is_time(&mut self.often, OFTEN) {
            let now = processor(&read("/proc/stat"));
            status.processor = now.map(|now| share_since(self.processor, now));
            self.processor = now;
            status.memory = memory(&read("/proc/meminfo"));
            let now = network(&read("/proc/net/dev")).map(|bytes| (Instant::now(), bytes));
            status.network = now.map(|(when, bytes)| match self.network {
                Some((before, first)) => (bytes.saturating_sub(first) as f64 / (when - before).as_secs_f64().max(0.1)) as u64,
                None => 0,
            });
            self.network = now;
        }
        if is_time(&mut self.seldom, SELDOM) {
            status.disk = sys::space(Path::new("/")).and_then(|(free, all)| share(all.saturating_sub(free), all));
            status.wifi = wifi(&read("/proc/net/wireless"));
            status.battery = battery();
        }
    }
}

/// In hundredths, to the nearest.
fn share(part: u64, all: u64) -> Option<u32> {
    (all > 0).then(|| ((part.min(all) as u128 * 100 + all as u128 / 2) / all as u128) as u32)
}

/// The time that all cores together were busy, and all of it, since the start.
fn processor(stat: &str) -> Option<(u64, u64)> {
    let times: Vec<u64> = stat.lines().next()?.strip_prefix("cpu ")?.split_whitespace().map_while(|word| word.parse().ok()).collect();
    // (User, nice, system, idle, waiting for a disk, interrupts and what a
    // virtual machine wasn't given. What comes after is in the first two.)
    let [_, _, _, idle, ..] = times[..] else { return None };
    let all = times.iter().take(8).sum::<u64>();
    Some((all - idle - times.get(4).unwrap_or(&0), all))
}

fn share_since(before: Option<(u64, u64)>, now: (u64, u64)) -> u32 {
    let (busy, all) = before.unwrap_or_default();
    share(now.0.saturating_sub(busy), now.1.saturating_sub(all)).unwrap_or(0)
}

fn memory(meminfo: &str) -> Option<u32> {
    let field = |name: &str| meminfo.lines().find_map(|line| line.strip_prefix(name)?.split_whitespace().next()?.parse::<u64>().ok());
    let all = field("MemTotal:")?;
    share(all.saturating_sub(field("MemAvailable:")?), all)
}

/// All that every card received and sent. None without one.
fn network(dev: &str) -> Option<u64> {
    let cards = dev.lines().filter_map(|line| line.split_once(':')).filter(|(name, _)| name.trim() != "lo");
    cards.filter_map(|(_, counts)| {
        let counts: Vec<u64> = counts.split_whitespace().map_while(|word| word.parse().ok()).collect();
        Some(counts.first()?.saturating_add(*counts.get(8)?))
    }).reduce(u64::saturating_add)
}

/// Each card has a line, with how good its connection is in the third place:
/// 0 without one.
fn wifi(wireless: &str) -> Option<bool> {
    let cards = wireless.lines().filter_map(|line| line.split_once(':'));
    cards.filter_map(|(_, words)| words.split_whitespace().nth(1)?.trim_end_matches('.').parse::<i32>().ok()).map(|good| good > 0).reduce(|one, other| one || other)
}

/// With several, all together.
fn battery() -> Option<(u32, bool)> {
    const PLACE: &str = "/sys/class/power_supply";
    let (mut sum, mut count, mut mains) = (0, 0, false);
    for place in fs::read_dir(PLACE).ok()?.flatten().map(|entry| entry.path()) {
        let read = |name: &str| fs::read_to_string(place.join(name)).map(|text| text.trim().to_string()).unwrap_or_default();
        match read("type").as_str() {
            "Mains" => mains |= read("online") == "1",
            // (Not a wireless mouse's.)
            "Battery" if read("scope") != "Device" => {
                if let Ok(percent) = read("capacity").parse::<u32>() {
                    (sum, count) = (sum + percent.min(100), count + 1);
                }
                mains |= read("status") == "Charging";
            }
            _ => {}
        }
    }
    (count > 0).then(|| (sum / count, mains))
}

#[test]
fn as_linux_writes_them() {
    assert_eq!(processor("cpu  100 0 50 800 50 0 0 0 7 7\ncpu0 1 2 3"), Some((150, 1000)));
    assert_eq!([processor(""), processor("cpu  1 2"), processor("cpu0 1 2 3 4")], [None; 3]);
    assert_eq!(share_since(Some((150, 1000)), (200, 1200)), 25);
    assert_eq!([share_since(Some((150, 1000)), (150, 1000)), share_since(Some((9, 9)), (1, 1)), share_since(None, (150, 1000))], [0, 0, 15]);
    assert_eq!(memory("MemTotal:       1000 kB\nMemFree:  100 kB\nMemAvailable:   620 kB\n"), Some(38));
    assert_eq!([memory("MemTotal: 0 kB\nMemAvailable: 0 kB"), memory("MemTotal: 5 kB"), memory("")], [None; 3]);
    let heading = "Inter-|   Receive  |  Transmit\n face |bytes    packets|bytes\n";
    let card = |name: &str, first: u64| format!("{name:>6}: {first} 2 0 0 0 0 0 0 40 5 0 0 0 0 0 0\n");
    assert_eq!(network(&format!("{heading}{}{}{}", card("lo", 999), card("eth0", 60), card("wlan0", 100))), Some(240));
    assert_eq!([network(&format!("{heading}{}", card("lo", 999))), network(" eth0: 1 2"), network("")], [None; 3]);
    let wireless = |good: &str| wifi(&format!("Inter-| sta-|   Quality\n face | tus | link level noise\n wlan0: 0000   {good}  -55.  -256        0\n"));
    assert_eq!([wireless("55."), wireless("0."), wireless("0"), wifi("Inter-| sta-|\n")], [Some(true), Some(false), Some(false), None]);
}
