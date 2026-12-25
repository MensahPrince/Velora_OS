// ============================================================
// aml.rs
// Runs the programs in the firmware's ACPI tables ("AML", the ACPI
// specification, 6.5, chapters 19 and 20). What's on a PC's board and can't
// be found by asking a bus is described there: a laptop's touchpad, its
// battery, its lid. Often the answer is worked out, from what the firmware
// found when the PC was switched on, so reading the tables isn't enough.
//
//   aml.rs      the names in the tables, and what they stand for
//   run.rs      the instructions
//   fields.rs   parts of registers and buffers that have names
//   battery.rs  what they say about a battery
//
// A program is only run when something is asked of it, and only what's asked:
// nothing here sets a PC up. It may touch the PC's registers, by way of
// `Machine`. One that goes on for too long, nests too deeply or makes no
// sense ends with an error, and costs only the answer.
// ============================================================

pub mod battery;
mod fields;
pub mod resources;
mod run;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use fields::{Field, Part, Region};

pub type Outcome<T> = Result<T, String>;

/// The PC, as the programs see it.
pub trait Machine {
    /// Read `bits` (8, 16, 32 or 64) at an address in one of the address
    /// spaces below.
    fn read(&mut self, space: u8, address: u64, bits: u32) -> Outcome<u64>;
    fn write(&mut self, space: u8, address: u64, bits: u32, value: u64) -> Outcome<()>;
    fn pause(&mut self, microseconds: u64);
    /// In steps of 100 ns.
    fn clock(&mut self) -> u64;
}

pub const MEMORY: u8 = 0;
pub const PORTS: u8 = 1;
/// The address has the bus from bit 24 on, the slot from 19, the function
/// from 16, and then the register.
pub const PCI: u8 = 2;
/// The embedded controller's: see ec.rs.
pub const EMBEDDED: u8 = 3;

type Bytes = Rc<RefCell<Vec<u8>>>;
type List = Rc<RefCell<Vec<Value>>>;
/// A place in the tree of names.
pub type Node = usize;
const ROOT: Node = 0;

#[derive(Clone, Default)]
pub enum Value {
    #[default]
    None,
    Integer(u64),
    Text(Bytes),
    Buffer(Bytes),
    Package(List),
    /// Not a value, but where one is.
    At(Place),
    /// A name in a package, looked up only when it's used: what it stands
    /// for may come later in the tables.
    Named(Node, Name),
}

#[derive(Clone)]
pub enum Place {
    /// What's stored there is lost.
    Nowhere,
    Node(Node),
    Local(Variables, usize),
    Argument(Variables, usize),
    Element(List, usize),
    Byte(Bytes, usize),
}

/// A method's seven arguments and eight variables, for as long as it runs.
#[derive(Default)]
pub struct Held {
    arguments: [Value; 7],
    locals: [Value; 8],
}
type Variables = Rc<RefCell<Held>>;

/// A name as it's written: from the root, or so many levels up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    root: bool,
    up: usize,
    parts: Vec<[u8; 4]>,
}

impl Name {
    /// From the way people write it: `\_SB.PCI0`, with or without the
    /// underscores at the ends.
    pub fn from_text(text: &str) -> Option<Name> {
        let rest = text.trim_start_matches('\\');
        let root = rest.len() != text.len();
        let short = rest.trim_start_matches('^');
        let up = rest.len() - short.len();
        let mut parts = Vec::new();
        for part in short.split('.').filter(|part| !part.is_empty()) {
            let mut name = [b'_'; 4];
            name.get_mut(..part.len())?.copy_from_slice(part.as_bytes());
            parts.push(name);
        }
        Some(Name { root, up, parts })
    }

    fn text(&self) -> String {
        let mut text = String::from(if self.root { "\\" } else { "" });
        (0..self.up).for_each(|_| text.push('^'));
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                text.push('.');
            }
            text.extend(part.iter().map(|&byte| byte as char));
        }
        text
    }
}

/// A stretch of one of the tables.
#[derive(Clone)]
struct Code {
    table: Rc<[u8]>,
    at: usize,
    end: usize,
}

#[derive(Clone)]
enum Object {
    /// Only a place for other names.
    Scope,
    Device,
    /// Power for devices, which is switched on and off by its methods.
    Power,
    Processor,
    Zone,
    Value(Value),
    Method { code: Code, arguments: usize },
    Region(Region),
    Field(Field),
    Part(Part),
    Mutex,
    Event,
    Alias(Node),
    /// The one method that isn't in the tables: which systems this one is
    /// like.
    WhichSystem,
}

struct Entry {
    name: [u8; 4],
    parent: Node,
    children: BTreeMap<[u8; 4], Node>,
    object: Object,
}

/// How many steps a program may take, and how deep it may nest: terms in
/// terms, and methods in methods.
const STEPS: u32 = 2_000_000;
const DEEPEST: u32 = 100;
const MOST_CALLS: u32 = 24;
/// The most memory one value may take.
const LARGEST: u64 = 1 << 20;

pub struct Programs<M: Machine> {
    pub machine: M,
    entries: Vec<Entry>,
    /// Old tables count in 32 bits.
    wide: bool,
    steps: u32,
    depth: u32,
    calls: u32,
    /// What went wrong while the tables were read, for the log.
    pub complaints: Vec<String>,
}

impl<M: Machine> Programs<M> {
    /// Read the tables: the DSDT first, then the SSDTs. A program in one that
    /// can't be read costs the rest of that table.
    pub fn new<'a>(machine: M, tables: impl Iterator<Item = &'a [u8]>) -> Programs<M> {
        let root = Entry { name: *b"\\___", parent: ROOT, children: BTreeMap::new(), object: Object::Scope };
        let mut programs = Programs { machine, entries: Vec::from([root]), wide: true, steps: 0, depth: 0, calls: 0, complaints: Vec::new() };
        for name in [b"_GPE", b"_PR_", b"_SB_", b"_SI_", b"_TZ_"] {
            programs.add(ROOT, *name, Object::Scope);
        }
        programs.add(ROOT, *b"_GL_", Object::Mutex);
        programs.add(ROOT, *b"_OSI", Object::WhichSystem);
        programs.add(ROOT, *b"_REV", Object::Value(Value::Integer(2)));
        programs.add(ROOT, *b"_OS_", Object::Value(text(b"Microsoft Windows NT")));
        for (number, table) in tables.enumerate() {
            const HEADER: usize = 36;
            const REVISION: usize = 8;
            if table.len() < HEADER {
                continue;
            }
            if number == 0 {
                programs.wide = table[REVISION] >= 2;
            }
            if let Err(why) = programs.load(Code { table: Rc::from(table), at: HEADER, end: table.len() }) {
                programs.complaints.push(format!("table {number}: {why}"));
            }
        }
        programs
    }

    fn add(&mut self, parent: Node, name: [u8; 4], object: Object) -> Node {
        let node = self.entries.len();
        self.entries.push(Entry { name, parent, children: BTreeMap::new(), object });
        self.entries[parent].children.insert(name, node);
        node
    }

    /// Forget the names from `first` on: a method made them, and has ended.
    fn forget_from(&mut self, first: Node) {
        for node in first..self.entries.len() {
            let (parent, name) = (self.entries[node].parent, self.entries[node].name);
            if parent < first && self.entries[parent].children.get(&name) == Some(&node) {
                self.entries[parent].children.remove(&name);
            }
        }
        self.entries.truncate(first);
    }

    /// (What a method has made may still be named somewhere after its end.)
    fn object(&self, node: Node) -> Object {
        self.entries.get(node).map_or(Object::Scope, |entry| entry.object.clone())
    }

    fn child(&self, node: Node, name: [u8; 4]) -> Option<Node> {
        let child = *self.entries.get(node)?.children.get(&name)?;
        Some(if let Object::Alias(real) = self.entries[child].object { real } else { child })
    }

    /// What a name means, seen from `scope`.
    fn find(&self, scope: Node, name: &Name) -> Option<Node> {
        let mut at = if name.root { ROOT } else { scope };
        for _ in 0..name.up {
            at = self.entries.get(at)?.parent;
        }
        // One alone is looked for further and further up.
        if let [part] = name.parts[..]
            && !name.root
            && name.up == 0
        {
            loop {
                if let Some(found) = self.child(at, part) {
                    return Some(found);
                }
                if at == ROOT {
                    return None;
                }
                at = self.entries.get(at)?.parent;
            }
        }
        name.parts.iter().try_fold(at, |at, part| self.child(at, *part))
    }

    // --------------------------------------------------------------
    // For the drivers.
    // --------------------------------------------------------------

    /// The device at `path`, or anything else that has a name.
    pub fn node(&self, from: Node, path: &str) -> Option<Node> {
        self.find(from, &Name::from_text(path)?)
    }

    /// What `node` itself, and nothing further up, has by this name.
    pub fn own(&self, node: Node, name: &[u8; 4]) -> Option<Node> {
        self.child(node, *name)
    }

    pub fn path(&self, node: Node) -> String {
        let mut parts = Vec::new();
        let mut at = node;
        while at != ROOT {
            parts.push(self.entries[at].name);
            at = self.entries[at].parent;
        }
        parts.reverse();
        Name { root: true, up: 0, parts }.text()
    }

    /// All devices.
    pub fn devices(&self) -> Vec<Node> {
        (0..self.entries.len()).filter(|&node| matches!(self.entries[node].object, Object::Device)).collect()
    }

    /// The devices that `node` is in, from the outermost on, and itself.
    pub fn way_to(&self, node: Node) -> Vec<Node> {
        let mut way = Vec::new();
        let mut at = node;
        while at != ROOT {
            way.push(at);
            at = self.entries[at].parent;
        }
        way.reverse();
        way
    }

    /// Run a method, or read a name.
    pub fn evaluate(&mut self, node: Node, arguments: &[Value]) -> Outcome<Value> {
        (self.steps, self.depth, self.calls) = (0, 0, 0);
        let result = self.value_of(node, arguments)?;
        self.look_up(result)
    }

    /// The same, for what a device has by this name. None if it hasn't.
    pub fn ask(&mut self, device: Node, name: &[u8; 4], arguments: &[Value]) -> Option<Outcome<Value>> {
        let node = self.own(device, name)?;
        Some(self.evaluate(node, arguments).map_err(|why| format!("{}: {why}", self.path(node))))
    }

    /// Whether what it has for an identity (`_HID` or `_CID`) is `wanted`.
    pub fn is_a(&mut self, device: Node, name: &[u8; 4], wanted: &str) -> bool {
        let Some(Ok(value)) = self.ask(device, name, &[]) else { return false };
        match value {
            // (It may have several.)
            Value::Package(list) => {
                let list: Vec<Value> = list.borrow().iter().take(32).cloned().collect();
                list.iter().any(|value| identity(value).is_some_and(|id| id == wanted))
            }
            value => identity(&value).is_some_and(|id| id == wanted),
        }
    }

    /// A number that a device has by this name.
    pub fn number(&mut self, device: Node, name: &[u8; 4]) -> Option<u64> {
        self.ask(device, name, &[])?.ok().and_then(|value| integer(&value))
    }

    /// Bytes that a device has by this name.
    pub fn bytes(&mut self, device: Node, name: &[u8; 4]) -> Option<Vec<u8>> {
        match self.ask(device, name, &[])?.ok()? {
            Value::Buffer(bytes) => Some(bytes.borrow().clone()),
            _ => None,
        }
    }

    /// The numbers in a package that a device has by this name.
    pub fn numbers(&mut self, device: Node, name: &[u8; 4]) -> Option<Vec<u64>> {
        match self.ask(device, name, &[])?.ok()? {
            Value::Package(list) => list.borrow().iter().map(integer).collect(),
            _ => None,
        }
    }

    /// The things that a package names.
    pub fn named(&mut self, device: Node, name: &[u8; 4]) -> Vec<Node> {
        let Some(Ok(Value::Package(list))) = self.ask(device, name, &[]) else { return Vec::new() };
        let list = list.borrow().clone();
        list.iter().filter_map(|value| match value {
            Value::At(Place::Node(node)) => Some(*node),
            Value::Named(scope, name) => self.find(*scope, name),
            _ => None,
        }).collect()
    }
}

pub fn text(bytes: &[u8]) -> Value {
    Value::Text(Rc::new(RefCell::new(bytes.to_vec())))
}

pub fn buffer(bytes: &[u8]) -> Value {
    Value::Buffer(Rc::new(RefCell::new(bytes.to_vec())))
}

pub fn integer(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(value) => Some(*value),
        Value::Buffer(bytes) => Some(bytes.borrow().iter().take(8).rev().fold(0, |sum, byte| sum << 8 | *byte as u64)),
        _ => None,
    }
}

/// An identity in letters: it may be written as one, or packed into a number
/// (three letters of five bits, and four digits).
pub fn identity(value: &Value) -> Option<String> {
    match value {
        Value::Text(bytes) => Some(bytes.borrow().iter().map(|&byte| byte as char).collect()),
        Value::Integer(packed) => {
            let packed = (*packed as u32).swap_bytes();
            let letter = |shift: u32| (b'@' + (packed >> shift & 0x1F) as u8) as char;
            Some(format!("{}{}{}{:04X}", letter(26), letter(21), letter(16), packed & 0xFFFF))
        }
        _ => None,
    }
}
