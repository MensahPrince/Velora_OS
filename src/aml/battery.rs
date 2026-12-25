// ============================================================
// aml/battery.rs
// What the firmware's programs say about a battery (the ACPI specification,
// 6.5, chapter 10).
// ============================================================

use super::{integer, Machine, Node, Outcome, Programs, Value};
use alloc::string::String;
use alloc::vec::Vec;

/// Which it is, and how much goes in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct About {
    /// It counts in milliwatts, and not in milliamperes.
    pub watts: bool,
    /// How much it held when it was new, and at its last full charge: in mWh
    /// or mAh.
    pub designed: Option<u64>,
    pub full: Option<u64>,
    /// In millivolts.
    pub voltage: Option<u64>,
    /// How often it has been charged.
    pub cycles: Option<u64>,
    pub model: String,
    pub maker: String,
    pub kind: String,
}

/// How it is right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub charging: bool,
    pub discharging: bool,
    /// How fast, in mW or mA, and what's left, in mWh or mAh.
    pub rate: Option<u64>,
    pub left: Option<u64>,
    pub voltage: Option<u64>,
}

/// All ones is "I don't know", and so is what no battery has.
fn known(value: Option<&Value>) -> Option<u64> {
    const MOST: u64 = 100_000_000;
    integer(value?).filter(|value| *value < MOST)
}

/// Text that firmware may have filled up with zeros and spaces.
fn words(value: Option<&Value>) -> String {
    let Some(Value::Text(bytes) | Value::Buffer(bytes)) = value else { return String::new() };
    let bytes = bytes.borrow();
    let text: String = bytes.iter().take(64).take_while(|byte| **byte != 0).filter(|byte| (0x20..0x7F).contains(*byte)).map(|byte| *byte as char).collect();
    String::from(text.trim())
}

fn list<M: Machine>(programs: &mut Programs<M>, battery: Node, name: &[u8; 4]) -> Option<Outcome<Vec<Value>>> {
    Some(match programs.ask(battery, name, &[])? {
        // (Some only name what's in it.)
        Ok(Value::Package(list)) => {
            let list = list.borrow().clone();
            Ok(list.into_iter().take(32).map(|value| programs.follow(value).unwrap_or_default()).collect())
        }
        Ok(_) => Err(String::from("not the list it should be")),
        Err(why) => Err(why),
    })
}

pub fn about<M: Machine>(programs: &mut Programs<M>, battery: Node) -> Outcome<About> {
    // The newer list begins with its version, and has more in the middle.
    let newer = match list(programs, battery, b"_BIX") {
        Some(Ok(list)) if list.len() >= 20 => Some(list),
        _ => None,
    };
    let (list, first, last) = match newer {
        Some(list) => (list, 1, 16),
        None => (list(programs, battery, b"_BIF").ok_or("it doesn't say what it is")??, 0, 9),
    };
    let cycles = if first == 1 { known(list.get(8)) } else { None };
    Ok(About {
        watts: known(list.get(first)) == Some(0),
        designed: known(list.get(first + 1)),
        full: known(list.get(first + 2)),
        voltage: known(list.get(first + 4)),
        cycles: cycles.filter(|count| *count > 0),
        model: words(list.get(last)),
        kind: words(list.get(last + 2)),
        maker: words(list.get(last + 3)),
    })
}

pub fn state<M: Machine>(programs: &mut Programs<M>, battery: Node, about: &About) -> Outcome<State> {
    let list = list(programs, battery, b"_BST").ok_or("it doesn't say how it is")??;
    let bits = list.first().and_then(integer).unwrap_or(0);
    let mut rate = list.get(1).and_then(integer);
    // Some give a current below 0, in 16 bits.
    if !about.watts {
        rate = rate.map(|rate| if (0x8000..0x1_0000).contains(&rate) { 0x1_0000 - rate } else { rate });
    }
    Ok(State {
        discharging: bits & 1 != 0,
        charging: bits & 2 != 0,
        rate: known(rate.map(Value::Integer).as_ref()),
        left: known(list.get(2)),
        voltage: known(list.get(3)),
    })
}

/// How full it is, in hundredths.
pub fn percent(about: &About, state: &State) -> Option<u64> {
    let full = about.full.filter(|full| *full > 0).or(about.designed).filter(|full| *full > 0)?;
    Some((state.left? * 100 + full / 2) / full).map(|percent| percent.min(100))
}
