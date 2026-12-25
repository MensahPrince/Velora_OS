// ============================================================
// aml/run.rs
// The instructions of the programs in the ACPI tables (the ACPI
// specification, chapter 20, "AML"). What makes new names is an instruction
// like any other, so reading a table is running it.
// ============================================================

use super::*;
use fields::Source;

/// How a stretch of instructions ended.
pub(super) enum Flow {
    On,
    Return(Value),
    Break,
    Continue,
}

/// Where a stretch of instructions runs: with which variables, and which
/// names around it.
#[derive(Clone)]
struct Frame {
    held: Variables,
    scope: Node,
}

const EXTENDED: u8 = 0x5B;

impl Code {
    fn peek(&self) -> Option<u8> {
        (self.at < self.end).then(|| self.table[self.at])
    }

    fn byte(&mut self) -> Outcome<u8> {
        let byte = self.peek().ok_or("it ends in the middle of something")?;
        self.at += 1;
        Ok(byte)
    }

    fn number(&mut self, bytes: usize) -> Outcome<u64> {
        (0..bytes).try_fold(0, |sum, i| Ok(sum | (self.byte()? as u64) << (8 * i)))
    }

    /// A length: how many bytes more it has is in its first one.
    fn length(&mut self) -> Outcome<usize> {
        let first = self.byte()? as usize;
        let more = first >> 6;
        if more == 0 {
            return Ok(first & 0x3F);
        }
        Ok(first & 0xF | (self.number(more)? as usize) << 4)
    }

    /// What has a length before it, which counts from its own start on. This
    /// goes on after it.
    fn block(&mut self) -> Outcome<Code> {
        let start = self.at;
        let end = start.checked_add(self.length()?).filter(|end| (self.at..=self.end).contains(end)).ok_or("a length that can't be")?;
        let inside = Code { table: self.table.clone(), at: self.at, end };
        self.at = end;
        Ok(inside)
    }

    fn part(&mut self) -> Outcome<[u8; 4]> {
        let part = [self.byte()?, self.byte()?, self.byte()?, self.byte()?];
        if !is_name(part[0]) || !part[1..].iter().all(|&byte| is_name(byte) || byte.is_ascii_digit()) {
            return Err(format!("a name that can't be ({part:02x?})"));
        }
        Ok(part)
    }

    fn name(&mut self) -> Outcome<Name> {
        let mut name = Name { root: false, up: 0, parts: Vec::new() };
        loop {
            match self.peek() {
                Some(b'\\') => name.root = true,
                Some(b'^') => name.up += 1,
                _ => break,
            }
            self.at += 1;
        }
        let count = match self.peek() {
            Some(0) => {
                self.at += 1;
                0
            }
            Some(0x2E) => {
                self.at += 1;
                2
            }
            Some(0x2F) => {
                self.at += 1;
                self.byte()?
            }
            _ => 1,
        };
        for _ in 0..count {
            name.parts.push(self.part()?);
        }
        Ok(name)
    }
}

fn is_name(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte == b'_'
}

fn starts_name(byte: u8) -> bool {
    is_name(byte) || matches!(byte, b'\\' | b'^' | 0x2E | 0x2F)
}

/// A value of its own, not one that others can change.
fn copy(value: &Value) -> Value {
    match value {
        Value::Text(bytes) => text(&bytes.borrow()),
        Value::Buffer(bytes) => buffer(&bytes.borrow()),
        Value::Package(list) => {
            let list: Vec<Value> = list.borrow().iter().map(copy).collect();
            Value::Package(Rc::new(RefCell::new(list)))
        }
        value => value.clone(),
    }
}

/// The numbers that `ObjectType` gives.
fn kind(value: &Value) -> u64 {
    match value {
        Value::Integer(_) => 1,
        Value::Text(_) => 2,
        Value::Buffer(_) => 3,
        Value::Package(_) => 4,
        _ => 0,
    }
}

impl<M: Machine> Programs<M> {
    pub(super) fn step(&mut self) -> Outcome<()> {
        self.steps += 1;
        if self.steps > STEPS { Err(String::from("it goes on for too long")) } else { Ok(()) }
    }

    pub(super) fn load(&mut self, mut code: Code) -> Outcome<()> {
        (self.steps, self.depth, self.calls) = (0, 0, 0);
        let frame = Frame { held: Variables::default(), scope: ROOT };
        self.run(&mut code, &frame).map(|_| ()).map_err(|why| format!("at {:#x}: {why}", code.at))
    }

    fn truth(&self, value: bool) -> Value {
        Value::Integer(if value { self.cut(!0) } else { 0 })
    }

    /// As many bits as numbers have.
    fn cut(&self, value: u64) -> u64 {
        if self.wide { value } else { value as u32 as u64 }
    }

    // --------------------------------------------------------------
    // Values: finding them, and making one kind of another.
    // --------------------------------------------------------------

    /// What `node` stands for: a method is run.
    pub(super) fn value_of(&mut self, node: Node, arguments: &[Value]) -> Outcome<Value> {
        match self.object(node) {
            Object::Value(value) => Ok(value),
            Object::Field(field) => self.read_field(&field),
            Object::Part(part) => Ok(self.read_part(&part)),
            Object::Method { code, .. } => self.call(node, code, arguments),
            Object::WhichSystem => {
                // Windows: that's what firmware is tried with. Those that
                // aren't Windows get less of the PC to work with.
                let like_it = matches!(arguments.first(), Some(Value::Text(name)) if name.borrow().starts_with(b"Windows 20"));
                Ok(self.truth(like_it))
            }
            Object::Alias(real) => self.value_of(real, arguments),
            _ => Ok(Value::At(Place::Node(node))),
        }
    }

    fn call(&mut self, node: Node, mut code: Code, arguments: &[Value]) -> Outcome<Value> {
        if self.calls >= MOST_CALLS {
            return Err(String::from("too many methods in methods"));
        }
        self.calls += 1;
        let held = Variables::default();
        for (to, from) in held.borrow_mut().arguments.iter_mut().zip(arguments) {
            *to = from.clone();
        }
        let first = self.entries.len();
        let result = self.run(&mut code, &Frame { held, scope: node });
        let result = result.and_then(|flow| match flow {
            Flow::Return(Value::At(place @ Place::Node(node))) if node >= first => self.read(&place),
            Flow::Return(value) => Ok(value),
            _ => Ok(Value::Integer(0)),
        });
        self.forget_from(first);
        self.calls -= 1;
        result.map_err(|why| if why.len() < 200 { format!("{why}, in {}", self.path(node)) } else { why })
    }

    pub(super) fn read(&mut self, place: &Place) -> Outcome<Value> {
        let value = match place {
            Place::Nowhere => Value::None,
            Place::Node(node) => self.value_of(*node, &[])?,
            Place::Local(held, index) => held.borrow().locals[*index].clone(),
            Place::Argument(held, index) => held.borrow().arguments[*index].clone(),
            Place::Element(list, index) => list.borrow().get(*index).cloned().unwrap_or_default(),
            Place::Byte(bytes, index) => Value::Integer(bytes.borrow().get(*index).copied().unwrap_or(0) as u64),
        };
        self.look_up(value)
    }

    /// A name from a package: what it stands for, if that's a value.
    pub(super) fn look_up(&mut self, value: Value) -> Outcome<Value> {
        let Value::Named(scope, name) = &value else { return Ok(value) };
        let node = self.find(*scope, name).ok_or_else(|| format!("there's no {}", name.text()))?;
        Ok(match self.object(node) {
            Object::Value(value) => value,
            _ => Value::At(Place::Node(node)),
        })
    }

    /// The value itself, if this only says where it is.
    pub(super) fn follow(&mut self, value: Value) -> Outcome<Value> {
        let mut value = self.look_up(value)?;
        for _ in 0..8 {
            let Value::At(place) = &value else { return Ok(value) };
            value = self.read(&place.clone())?;
        }
        Err(String::from("a reference that leads nowhere"))
    }

    pub(super) fn integer(&mut self, value: &Value) -> Outcome<u64> {
        let value = self.follow(value.clone())?;
        let number = match &value {
            Value::Integer(number) => *number,
            Value::Buffer(_) => integer(&value).unwrap_or(0),
            // As far as it's hexadecimal.
            Value::Text(bytes) => bytes.borrow().iter().map_while(|&byte| (byte as char).to_digit(16)).take(16).fold(0, |sum, digit| sum << 4 | digit as u64),
            _ => return Err(String::from("something that's no number")),
        };
        Ok(self.cut(number))
    }

    /// The bytes of a text or buffer, or what a number is as one.
    fn as_bytes(&mut self, value: &Value) -> Outcome<Vec<u8>> {
        Ok(match self.follow(value.clone())? {
            Value::Text(bytes) | Value::Buffer(bytes) => bytes.borrow().clone(),
            Value::Integer(number) => number.to_le_bytes()[..if self.wide { 8 } else { 4 }].to_vec(),
            _ => return Err(String::from("something that has no bytes")),
        })
    }

    fn as_text(&mut self, value: &Value) -> Outcome<Vec<u8>> {
        Ok(match self.follow(value.clone())? {
            Value::Text(bytes) => bytes.borrow().clone(),
            Value::Integer(number) if self.wide => format!("{number:016X}").into_bytes(),
            Value::Integer(number) => format!("{number:08X}").into_bytes(),
            Value::Buffer(bytes) => {
                let parts: Vec<String> = bytes.borrow().iter().map(|byte| format!("{byte:02X}")).collect();
                parts.join(" ").into_bytes()
            }
            _ => return Err(String::from("something that's no text")),
        })
    }

    // --------------------------------------------------------------
    // Storing.
    // --------------------------------------------------------------

    pub(super) fn store(&mut self, place: &Place, value: &Value) -> Outcome<()> {
        match place {
            Place::Nowhere => {}
            Place::Node(node) => self.store_in(*node, value)?,
            Place::Local(held, index) => held.borrow_mut().locals[*index] = copy(value),
            Place::Argument(held, index) => {
                // If that's a reference, it's what it leads to that changes.
                let was = held.borrow().arguments[*index].clone();
                match was {
                    Value::At(place) if !matches!(place, Place::Argument(..)) => self.store(&place, value)?,
                    _ => held.borrow_mut().arguments[*index] = copy(value),
                }
            }
            Place::Element(list, index) => {
                let value = copy(value);
                if let Some(element) = list.borrow_mut().get_mut(*index) {
                    *element = value;
                }
            }
            Place::Byte(bytes, index) => {
                let value = self.integer(value)?;
                if let Some(byte) = bytes.borrow_mut().get_mut(*index) {
                    *byte = value as u8;
                }
            }
        }
        Ok(())
    }

    /// Store something under a name. It becomes the kind of thing that's
    /// there already.
    pub(super) fn store_in(&mut self, node: Node, value: &Value) -> Outcome<()> {
        match self.object(node) {
            Object::Field(field) => self.write_field(&field, value),
            Object::Part(part) => self.write_part(&part, value),
            Object::Value(Value::Integer(_)) => {
                let value = self.integer(value)?;
                self.entries[node].object = Object::Value(Value::Integer(value));
                Ok(())
            }
            Object::Value(Value::Text(bytes)) if !matches!(value, Value::Package(_)) => {
                let value = self.as_text(value)?;
                *bytes.borrow_mut() = value;
                Ok(())
            }
            // It stays as long as it is, and its parts have their names.
            Object::Value(Value::Buffer(bytes)) if !matches!(value, Value::Package(_)) => {
                let mut value = self.as_bytes(value)?;
                let length = bytes.borrow().len();
                if length > 0 {
                    value.resize(length, 0);
                }
                *bytes.borrow_mut() = value;
                Ok(())
            }
            Object::Value(_) => {
                self.entries[node].object = Object::Value(copy(value));
                Ok(())
            }
            Object::Alias(real) => self.store_in(real, value),
            _ => Err(format!("storing in {}, which holds nothing", self.path(node))),
        }
    }

    // --------------------------------------------------------------
    // Running.
    // --------------------------------------------------------------

    fn run(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Flow> {
        self.depth += 1;
        if self.depth > DEEPEST {
            return Err(String::from("it's nested too deeply"));
        }
        while code.peek().is_some() {
            match self.statement(code, frame)? {
                Flow::On => {}
                flow => {
                    self.depth -= 1;
                    return Ok(flow);
                }
            }
        }
        self.depth -= 1;
        Ok(Flow::On)
    }

    fn statement(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Flow> {
        self.step()?;
        let at = code.at;
        match code.byte()? {
            0xA0 => {
                let mut inside = code.block()?;
                let condition = self.number_term(&mut inside, frame)? != 0;
                let otherwise = if code.peek() == Some(0xA1) {
                    code.at += 1;
                    Some(code.block()?)
                } else {
                    None
                };
                if condition {
                    return self.run(&mut inside, frame);
                }
                if let Some(mut otherwise) = otherwise {
                    return self.run(&mut otherwise, frame);
                }
            }
            0xA2 => {
                let inside = code.block()?;
                loop {
                    let mut round = inside.clone();
                    self.step()?;
                    if self.number_term(&mut round, frame)? == 0 {
                        break;
                    }
                    match self.run(&mut round, frame)? {
                        Flow::Break => break,
                        Flow::Return(value) => return Ok(Flow::Return(value)),
                        _ => {}
                    }
                }
            }
            0x9F => return Ok(Flow::Continue),
            0xA3 | 0xCC => {}
            0xA4 => return Ok(Flow::Return(self.term(code, frame)?)),
            0xA5 => return Ok(Flow::Break),
            _ => {
                code.at = at;
                if !self.definition(code, frame)? {
                    self.term(code, frame)?;
                }
            }
        }
        Ok(Flow::On)
    }

    /// Make a new name.
    fn make(&mut self, frame: &Frame, name: &Name, object: Object) -> Outcome<Node> {
        let mut scope = if name.root { ROOT } else { frame.scope };
        for _ in 0..name.up {
            scope = self.entries.get(scope).map_or(ROOT, |entry| entry.parent);
        }
        let (last, before) = name.parts.split_last().ok_or("a new thing without a name")?;
        for part in before {
            scope = self.child(scope, *part).ok_or_else(|| format!("there's no place for {}", name.text()))?;
        }
        if scope >= self.entries.len() {
            return Err(format!("there's no place for {}", name.text()));
        }
        if let Some(old) = self.entries[scope].children.get(last).copied() {
            // One that's there already: two tables may both have it. What's in
            // it stays.
            self.entries[old].object = object;
            return Ok(old);
        }
        Ok(self.add(scope, *last, object))
    }

    /// If an instruction that makes a name is next, do it. Whether it was.
    fn definition(&mut self, code: &mut Code, frame: &Frame) -> Outcome<bool> {
        let at = code.at;
        let extended = code.peek() == Some(EXTENDED);
        code.at += extended as usize;
        match (extended, code.byte()?) {
            (false, 0x06) => {
                let (real, name) = (code.name()?, code.name()?);
                if let Some(real) = self.find(frame.scope, &real) {
                    self.make(frame, &name, Object::Alias(real))?;
                }
            }
            (false, 0x08) => {
                let name = code.name()?;
                let value = self.term(code, frame)?;
                let value = copy(&value);
                self.make(frame, &name, Object::Value(value))?;
            }
            (false, 0x10) => {
                let mut inside = code.block()?;
                let name = inside.name()?;
                // (For something in a table that this PC hasn't got.)
                if let Some(scope) = self.find(frame.scope, &name) {
                    self.inside(&mut inside, frame, scope)?;
                }
            }
            (false, 0x14) => {
                let mut inside = code.block()?;
                let name = inside.name()?;
                let arguments = inside.byte()? as usize & 7;
                self.make(frame, &name, Object::Method { code: inside, arguments })?;
            }
            // Something that another table has.
            (false, 0x15) => {
                code.name()?;
                code.number(2)?;
            }
            (false, how @ (0x8A..=0x8D | 0x8F)) => {
                let bytes = self.shared_bytes(code, frame)?;
                let index = self.number_term(code, frame)?;
                let (scale, bits) = match how {
                    0x8A => (8, 32),
                    0x8B => (8, 16),
                    0x8C => (8, 8),
                    0x8D => (1, 1),
                    _ => (8, 64),
                };
                let name = code.name()?;
                self.make_part(frame, &name, bytes, index.saturating_mul(scale), bits, false)?;
            }
            (true, 0x13) => {
                let bytes = self.shared_bytes(code, frame)?;
                let (bit, bits) = (self.number_term(code, frame)?, self.number_term(code, frame)?);
                let name = code.name()?;
                self.make_part(frame, &name, bytes, bit, bits, true)?;
            }
            (true, 0x01) => {
                let name = code.name()?;
                code.byte()?;
                self.make(frame, &name, Object::Mutex)?;
            }
            (true, 0x02) => {
                let name = code.name()?;
                self.make(frame, &name, Object::Event)?;
            }
            (true, 0x80) => {
                let name = code.name()?;
                let space = code.byte()?;
                let (start, length) = (self.number_term(code, frame)?, self.number_term(code, frame)?);
                self.make(frame, &name, Object::Region(Region { space, start, length, device: None }))?;
            }
            // A table as a region: nothing that's asked here needs it.
            (true, 0x88) => {
                let name = code.name()?;
                for _ in 0..3 {
                    self.term(code, frame)?;
                }
                self.make(frame, &name, Object::Region(Region { space: 0xFF, start: 0, length: 0, device: None }))?;
            }
            (true, 0x81) => {
                let mut inside = code.block()?;
                let region = inside.name()?;
                let region = self.find(frame.scope, &region);
                self.fields(&mut inside, frame, region.map(Source::Region))?;
            }
            (true, 0x86) => {
                let mut inside = code.block()?;
                let (index, data) = (inside.name()?, inside.name()?);
                let found = self.find(frame.scope, &index).zip(self.find(frame.scope, &data));
                self.fields(&mut inside, frame, found.map(|(index, data)| Source::Index { index, data }))?;
            }
            (true, 0x87) => {
                let mut inside = code.block()?;
                let (region, bank) = (inside.name()?, inside.name()?);
                let value = self.number_term(&mut inside, frame)?;
                let found = self.find(frame.scope, &region).zip(self.find(frame.scope, &bank));
                self.fields(&mut inside, frame, found.map(|(region, bank)| Source::Bank { region, bank, value }))?;
            }
            (true, which @ (0x82..=0x85)) => {
                let mut inside = code.block()?;
                let name = inside.name()?;
                let (skip, object) = match which {
                    0x82 => (0, Object::Device),
                    0x83 => (6, Object::Processor),
                    0x84 => (3, Object::Power),
                    _ => (0, Object::Zone),
                };
                inside.number(skip)?;
                let node = self.make(frame, &name, object)?;
                self.inside(&mut inside, frame, node)?;
            }
            _ => {
                code.at = at;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Run what's inside a scope, device or the like.
    fn inside(&mut self, code: &mut Code, frame: &Frame, scope: Node) -> Outcome<()> {
        self.run(code, &Frame { held: frame.held.clone(), scope }).map(|_| ())
    }

    fn make_part(&mut self, frame: &Frame, name: &Name, bytes: Bytes, bit: u64, bits: u64, always_bytes: bool) -> Outcome<()> {
        let length = bytes.borrow().len() as u64 * 8;
        if bits == 0 || bit.checked_add(bits).is_none_or(|end| end > length) {
            return Err(format!("{} would be beyond its buffer's end", name.text()));
        }
        self.make(frame, name, Object::Part(Part { bytes, bit: bit as usize, bits: bits as usize, always_bytes }))?;
        Ok(())
    }

    /// A buffer that's to be changed in place.
    fn shared_bytes(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Bytes> {
        let value = self.term(code, frame)?;
        match self.follow(value)? {
            Value::Buffer(bytes) | Value::Text(bytes) => Ok(bytes),
            _ => Err(String::from("a part of something that's no buffer")),
        }
    }

    /// The names in a list of fields. Without a source (it's in a table that
    /// isn't there) they're skipped.
    fn fields(&mut self, code: &mut Code, frame: &Frame, source: Option<Source>) -> Outcome<()> {
        let flags = code.byte()?;
        let width = |access: u8| match access & 0xF {
            2 => 16,
            3 => 32,
            4 => 64,
            _ => 8,
        };
        let (mut access, around, mut bit) = (width(flags), flags >> 5 & 3, 0);
        while let Some(next) = code.peek() {
            self.step()?;
            match next {
                0x00 => {
                    code.at += 1;
                    bit += code.length()? as u64;
                }
                0x01 | 0x03 => {
                    code.at += 1;
                    access = width(code.byte()?);
                    code.number(if next == 1 { 1 } else { 2 })?;
                }
                0x02 => {
                    code.at += 1;
                    if code.peek() == Some(0x11) {
                        self.term(code, frame)?;
                    } else {
                        code.name()?;
                    }
                }
                _ => {
                    let part = code.part()?;
                    let bits = code.length()? as u64;
                    if let Some(source) = &source {
                        let name = Name { root: false, up: 0, parts: Vec::from([part]) };
                        self.make(frame, &name, Object::Field(Field { source: source.clone(), bit, bits, width: access, around }))?;
                    }
                    bit += bits;
                }
            }
        }
        Ok(())
    }

    fn number_term(&mut self, code: &mut Code, frame: &Frame) -> Outcome<u64> {
        let value = self.term(code, frame)?;
        self.integer(&value)
    }

    /// Where something is to be stored, or what's meant by a name.
    fn place(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Place> {
        let first = code.peek().ok_or("it ends in the middle of something")?;
        Ok(match first {
            0x00 => {
                code.at += 1;
                Place::Nowhere
            }
            0x60..=0x67 => {
                code.at += 1;
                Place::Local(frame.held.clone(), first as usize - 0x60)
            }
            0x68..=0x6E => {
                code.at += 1;
                Place::Argument(frame.held.clone(), first as usize - 0x68)
            }
            EXTENDED if code.table.get(code.at + 1) == Some(&0x31) => {
                code.at += 2;
                Place::Nowhere // for whoever debugs the firmware
            }
            _ if starts_name(first) => {
                let at = code.at;
                let name = code.name()?;
                let node = self.find(frame.scope, &name).ok_or_else(|| format!("there's no {}", name.text()))?;
                if let Object::Method { arguments: 1.., .. } = self.object(node) {
                    // One that says where.
                    code.at = at;
                    return self.place_from_term(code, frame);
                }
                Place::Node(node)
            }
            _ => return self.place_from_term(code, frame),
        })
    }

    fn place_from_term(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Place> {
        match self.term(code, frame)? {
            Value::At(place) => Ok(place),
            _ => Err(String::from("a value where a place should be")),
        }
    }

    /// Two numbers, and the place for what comes of them.
    fn calculate(&mut self, code: &mut Code, frame: &Frame, how: impl FnOnce(u64, u64) -> Outcome<u64>) -> Outcome<Value> {
        let (a, b) = (self.number_term(code, frame)?, self.number_term(code, frame)?);
        let result = Value::Integer(self.cut(how(a, b)?));
        self.deliver(code, frame, result)
    }

    /// Store a result where the instruction says, and give it as well.
    fn deliver(&mut self, code: &mut Code, frame: &Frame, result: Value) -> Outcome<Value> {
        let place = self.place(code, frame)?;
        self.store(&place, &result)?;
        Ok(result)
    }

    /// The next term, and what comes of it.
    fn term(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Value> {
        self.step()?;
        self.depth += 1;
        if self.depth > DEEPEST {
            return Err(String::from("it's nested too deeply"));
        }
        let first = code.byte()?;
        let result = match first {
            0x00 => Ok(Value::Integer(0)),
            0x01 => Ok(Value::Integer(1)),
            0xFF => Ok(Value::Integer(self.cut(!0))),
            0x0A => code.number(1).map(Value::Integer),
            0x0B => code.number(2).map(Value::Integer),
            0x0C => code.number(4).map(Value::Integer),
            0x0E => code.number(8).map(|number| Value::Integer(self.cut(number))),
            0x60..=0x67 => Ok(frame.held.borrow().locals[first as usize - 0x60].clone()),
            0x68..=0x6E => Ok(frame.held.borrow().arguments[first as usize - 0x68].clone()),
            0x0D | 0x11..=0x13 => self.literal(first, code, frame),
            0x72 | 0x74 | 0x77..=0x82 | 0x85 | 0x75 | 0x76 | 0x90..=0x95 => self.arithmetic(first, code, frame),
            0x73 | 0x84 | 0x87 | 0x88 | 0x89 | 0x8E | 0x96..=0x99 | 0x9C | 0x9E => self.on_values(first, code, frame),
            0x70 | 0x9D => {
                let value = self.term(code, frame)?;
                let value = self.look_up(value)?;
                let place = self.place(code, frame)?;
                match (first, &place) {
                    // As it is, whatever was there.
                    (0x9D, Place::Node(node)) if matches!(self.object(*node), Object::Value(_)) => self.entries[*node].object = Object::Value(copy(&value)),
                    _ => self.store(&place, &value)?,
                }
                Ok(value)
            }
            0x71 => self.place(code, frame).map(Value::At),
            0x83 => {
                let value = self.term(code, frame)?;
                match self.look_up(value)? {
                    Value::At(place) => self.read(&place),
                    // The name of something.
                    Value::Text(name) => {
                        let name = String::from_utf8_lossy(&name.borrow()).into_owned();
                        let node = Name::from_text(&name).and_then(|name| self.find(frame.scope, &name)).ok_or_else(|| format!("there's no {name}"))?;
                        self.value_of(node, &[])
                    }
                    value => Ok(value),
                }
            }
            // Telling the system about something: nobody listens yet.
            0x86 => {
                self.place(code, frame)?;
                self.term(code, frame)?;
                Ok(Value::Integer(0))
            }
            EXTENDED => self.extended(code, frame),
            _ if starts_name(first) => {
                code.at -= 1;
                self.by_name(code, frame)
            }
            _ => Err(format!("an instruction there isn't ({first:02x})")),
        };
        self.depth -= 1;
        result
    }

    fn by_name(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Value> {
        let name = code.name()?;
        let node = self.find(frame.scope, &name).ok_or_else(|| format!("there's no {}", name.text()))?;
        let count = match self.object(node) {
            Object::Method { arguments, .. } => arguments,
            Object::WhichSystem => 1,
            _ => 0,
        };
        let mut arguments = Vec::new();
        for _ in 0..count {
            arguments.push(self.term(code, frame)?);
        }
        self.value_of(node, &arguments)
    }

    fn literal(&mut self, first: u8, code: &mut Code, frame: &Frame) -> Outcome<Value> {
        if first == 0x0D {
            let start = code.at;
            while code.byte()? != 0 {}
            return Ok(text(&code.table[start..code.at - 1]));
        }
        let mut inside = code.block()?;
        if first == 0x11 {
            let length = self.number_term(&mut inside, frame)?;
            if length > LARGEST {
                return Err(String::from("a buffer that's too large"));
            }
            let given = &inside.table[inside.at..inside.end];
            let mut bytes = given.to_vec();
            bytes.resize(bytes.len().max(length as usize), 0);
            return Ok(Value::Buffer(Rc::new(RefCell::new(bytes))));
        }
        let count = if first == 0x12 { inside.byte()? as u64 } else { self.number_term(&mut inside, frame)? };
        if count > LARGEST / 64 {
            return Err(String::from("a package that's too large"));
        }
        let mut list = Vec::new();
        while let Some(next) = inside.peek().filter(|_| (list.len() as u64) < count) {
            let element = if starts_name(next) {
                Value::Named(frame.scope, inside.name()?)
            } else {
                self.term(&mut inside, frame)?
            };
            list.push(element);
        }
        list.resize(count as usize, Value::None);
        Ok(Value::Package(Rc::new(RefCell::new(list))))
    }

    fn arithmetic(&mut self, first: u8, code: &mut Code, frame: &Frame) -> Outcome<Value> {
        let bits = if self.wide { 64 } else { 32 };
        match first {
            0x72 => self.calculate(code, frame, |a, b| Ok(a.wrapping_add(b))),
            0x74 => self.calculate(code, frame, |a, b| Ok(a.wrapping_sub(b))),
            0x77 => self.calculate(code, frame, |a, b| Ok(a.wrapping_mul(b))),
            0x79 => self.calculate(code, frame, |a, b| Ok(if b < bits { a << b } else { 0 })),
            0x7A => self.calculate(code, frame, |a, b| Ok(if b < bits { a >> b } else { 0 })),
            0x7B => self.calculate(code, frame, |a, b| Ok(a & b)),
            0x7C => self.calculate(code, frame, |a, b| Ok(!(a & b))),
            0x7D => self.calculate(code, frame, |a, b| Ok(a | b)),
            0x7E => self.calculate(code, frame, |a, b| Ok(!(a | b))),
            0x7F => self.calculate(code, frame, |a, b| Ok(a ^ b)),
            0x85 => self.calculate(code, frame, |a, b| a.checked_rem(b).ok_or_else(|| String::from("a division by zero"))),
            0x78 => {
                let (a, b) = (self.number_term(code, frame)?, self.number_term(code, frame)?);
                if b == 0 {
                    return Err(String::from("a division by zero"));
                }
                self.deliver(code, frame, Value::Integer(a % b))?;
                self.deliver(code, frame, Value::Integer(a / b))
            }
            0x80..=0x82 => {
                let a = self.number_term(code, frame)?;
                let result = match first {
                    0x80 => self.cut(!a),
                    0x81 => 64 - a.leading_zeros() as u64,
                    _ => if a == 0 { 0 } else { a.trailing_zeros() as u64 + 1 },
                };
                self.deliver(code, frame, Value::Integer(result))
            }
            0x75 | 0x76 => {
                let place = self.place(code, frame)?;
                let value = self.read(&place)?;
                let value = self.integer(&value)?;
                let value = Value::Integer(self.cut(if first == 0x75 { value.wrapping_add(1) } else { value.wrapping_sub(1) }));
                self.store(&place, &value)?;
                Ok(value)
            }
            0x92 => {
                let a = self.number_term(code, frame)?;
                Ok(self.truth(a == 0))
            }
            0x90 | 0x91 => {
                let (a, b) = (self.number_term(code, frame)? != 0, self.number_term(code, frame)? != 0);
                Ok(self.truth(if first == 0x90 { a && b } else { a || b }))
            }
            _ => {
                let (a, b) = (self.term(code, frame)?, self.term(code, frame)?);
                let (a, b) = (self.follow(a)?, self.follow(b)?);
                // The second one is made into what the first one is.
                let order = match &a {
                    Value::Text(text) => {
                        let b = self.as_text(&b)?;
                        text.borrow().cmp(&b)
                    }
                    Value::Buffer(bytes) => {
                        let b = self.as_bytes(&b)?;
                        bytes.borrow().cmp(&b)
                    }
                    a => self.integer(a)?.cmp(&self.integer(&b)?),
                };
                Ok(self.truth(match first {
                    0x93 => order.is_eq(),
                    0x94 => order.is_gt(),
                    _ => order.is_lt(),
                }))
            }
        }
    }

    fn on_values(&mut self, first: u8, code: &mut Code, frame: &Frame) -> Outcome<Value> {
        match first {
            0x73 => {
                let (a, b) = (self.term(code, frame)?, self.term(code, frame)?);
                let result = match self.follow(a)? {
                    Value::Text(text) => {
                        let b = self.as_text(&b)?;
                        let joined = [&text.borrow()[..], &b].concat();
                        super::text(&joined)
                    }
                    a => {
                        let joined = [self.as_bytes(&a)?, self.as_bytes(&b)?].concat();
                        buffer(&joined)
                    }
                };
                self.limited(&result)?;
                self.deliver(code, frame, result)
            }
            // Two lists of resources in one: only one end, with no sum.
            0x84 => {
                let (a, b) = (self.term(code, frame)?, self.term(code, frame)?);
                let mut joined = Vec::new();
                for list in [a, b] {
                    let list = self.as_bytes(&list)?;
                    let end = crate::aml::resources::items(&list).map(|item| item.len()).sum::<usize>();
                    joined.extend_from_slice(&list[..end]);
                }
                joined.extend([0x79, 0]);
                self.deliver(code, frame, buffer(&joined))
            }
            0x87 | 0x8E => {
                let place = self.place(code, frame)?;
                if let (0x8E, Place::Node(node)) = (first, &place) {
                    let number = match self.object(*node) {
                        Object::Value(Value::At(_)) => 0,
                        Object::Value(value) => kind(&value),
                        Object::Field(_) => 5,
                        Object::Device => 6,
                        Object::Event => 7,
                        Object::Method { .. } | Object::WhichSystem => 8,
                        Object::Mutex => 9,
                        Object::Region(_) => 10,
                        Object::Power => 11,
                        Object::Processor => 12,
                        Object::Zone => 13,
                        Object::Part(_) => 14,
                        Object::Scope | Object::Alias(_) => 0,
                    };
                    return Ok(Value::Integer(number));
                }
                let value = self.read(&place)?;
                let value = self.follow(value)?;
                Ok(Value::Integer(match &value {
                    value if first == 0x8E => kind(value),
                    Value::Text(bytes) | Value::Buffer(bytes) => bytes.borrow().len() as u64,
                    Value::Package(list) => list.borrow().len() as u64,
                    _ => return Err(String::from("the size of something that has none")),
                }))
            }
            0x88 => {
                let list = self.term(code, frame)?;
                let index = self.number_term(code, frame)? as usize;
                let (place, length) = match self.follow(list)? {
                    Value::Package(list) => (Place::Element(list.clone(), index), list.borrow().len()),
                    Value::Text(bytes) | Value::Buffer(bytes) => (Place::Byte(bytes.clone(), index), bytes.borrow().len()),
                    _ => return Err(String::from("an index into something that has no parts")),
                };
                if index >= length {
                    return Err(format!("number {index} of only {length}"));
                }
                self.deliver(code, frame, Value::At(place))
            }
            0x89 => {
                let list = self.term(code, frame)?;
                let Value::Package(list) = self.follow(list)? else { return Err(String::from("a search in something that's no package")) };
                let mut tests = [(0, 0); 2];
                for test in &mut tests {
                    *test = (code.byte()?, self.number_term(code, frame)?);
                }
                let start = self.number_term(code, frame)? as usize;
                let length = list.borrow().len();
                for index in start..length {
                    self.step()?;
                    let element = list.borrow()[index].clone();
                    let Ok(value) = self.integer(&element) else { continue };
                    let fits = |(how, than): (u8, u64)| match how {
                        0 => true,
                        1 => value == than,
                        2 => value <= than,
                        3 => value < than,
                        4 => value >= than,
                        _ => value > than,
                    };
                    if tests.into_iter().all(fits) {
                        return Ok(Value::Integer(index as u64));
                    }
                }
                Ok(Value::Integer(self.cut(!0)))
            }
            0x96..=0x99 => {
                let value = self.term(code, frame)?;
                let value = self.follow(value)?;
                let result = match (first, &value) {
                    (0x96, _) => match &value {
                        // With the zero at its end.
                        Value::Text(bytes) if !bytes.borrow().is_empty() => buffer(&[&bytes.borrow()[..], &[0]].concat()),
                        value => buffer(&self.as_bytes(value)?),
                    },
                    (0x97 | 0x98, Value::Text(_)) => copy(&value),
                    (0x97 | 0x98, Value::Buffer(bytes)) => {
                        let parts: Vec<String> = bytes.borrow().iter().map(|byte| if first == 0x97 { format!("{byte}") } else { format!("0x{byte:02X}") }).collect();
                        super::text(parts.join(",").as_bytes())
                    }
                    (0x97, value) => super::text(format!("{}", self.integer(value)?).as_bytes()),
                    (0x98, value) => super::text(&self.as_text(value)?),
                    (_, Value::Text(bytes)) => {
                        let text = String::from_utf8_lossy(&bytes.borrow()).trim().to_ascii_lowercase();
                        let (digits, base) = text.strip_prefix("0x").map_or((&text[..], 10), |digits| (digits, 16));
                        Value::Integer(u64::from_str_radix(digits, base).map_err(|_| format!("{text:?}, which is no number"))?)
                    }
                    (_, value) => Value::Integer(self.integer(value)?),
                };
                self.deliver(code, frame, result)
            }
            0x9C => {
                let value = self.term(code, frame)?;
                let (bytes, most) = (self.as_bytes(&value)?, self.number_term(code, frame)?);
                let result = super::text(&bytes.iter().copied().take(most.min(LARGEST) as usize).take_while(|byte| *byte != 0).collect::<Vec<u8>>());
                self.deliver(code, frame, result)
            }
            _ => {
                let value = self.term(code, frame)?;
                let (start, count) = (self.number_term(code, frame)?, self.number_term(code, frame)?);
                let value = self.follow(value)?;
                let bytes = if matches!(value, Value::Buffer(_)) { self.as_bytes(&value)? } else { self.as_text(&value)? };
                let start = start.min(bytes.len() as u64) as usize;
                let end = start + count.min((bytes.len() - start) as u64) as usize;
                let result = if matches!(value, Value::Buffer(_)) { buffer(&bytes[start..end]) } else { super::text(&bytes[start..end]) };
                self.deliver(code, frame, result)
            }
        }
    }

    fn limited(&self, value: &Value) -> Outcome<()> {
        match value {
            Value::Text(bytes) | Value::Buffer(bytes) if bytes.borrow().len() as u64 > LARGEST => Err(String::from("something that's too large")),
            _ => Ok(()),
        }
    }

    /// Those with 0x5B before them.
    fn extended(&mut self, code: &mut Code, frame: &Frame) -> Outcome<Value> {
        const DAY: u64 = 86_400_000;
        match code.byte()? {
            0x12 => {
                // The one place where a name may be missing.
                let at = code.at;
                let place = match code.peek() {
                    Some(first) if starts_name(first) => {
                        let name = code.name()?;
                        self.find(frame.scope, &name).map(Place::Node)
                    }
                    _ => {
                        code.at = at;
                        Some(self.place(code, frame)?)
                    }
                };
                let target = self.place(code, frame)?;
                if let Some(place) = &place {
                    self.store(&target, &Value::At(place.clone()))?;
                }
                Ok(self.truth(place.is_some()))
            }
            // Another table, which says more about the processor: not needed.
            0x1F => {
                for _ in 0..6 {
                    self.term(code, frame)?;
                }
                Ok(Value::Integer(0))
            }
            0x20 => {
                self.place(code, frame)?;
                self.place(code, frame)?;
                Ok(Value::Integer(0))
            }
            how @ (0x21 | 0x22) => {
                let time = self.number_term(code, frame)?;
                // (No program has a reason to wait for long here.)
                self.machine.pause(if how == 0x21 { time.min(1000) } else { time.min(2000) * 1000 });
                Ok(Value::Integer(0))
            }
            // Nothing else runs these programs at the same time, so what's to
            // be had alone is free, and what's waited for never comes.
            0x23 => {
                self.place(code, frame)?;
                code.number(2)?;
                Ok(Value::Integer(0))
            }
            0x24 | 0x26 | 0x27 | 0x2A => {
                self.place(code, frame)?;
                Ok(Value::Integer(0))
            }
            0x25 => {
                self.place(code, frame)?;
                let time = self.number_term(code, frame)?.min(DAY);
                self.machine.pause(time.min(100) * 1000);
                Ok(self.truth(true))
            }
            how @ (0x28 | 0x29) => {
                let value = self.number_term(code, frame)?;
                let (from, to) = if how == 0x28 { (16, 10) } else { (10, 16) };
                let (mut rest, mut place, mut result) = (value, 1u64, 0u64);
                while rest > 0 {
                    result = result.wrapping_add((rest % from).wrapping_mul(place));
                    (rest, place) = (rest / from, place.wrapping_mul(to));
                }
                self.deliver(code, frame, Value::Integer(result))
            }
            0x30 => Ok(Value::Integer(0x2025_0807)),
            0x31 => Ok(Value::None),
            0x32 => {
                code.number(5)?;
                self.term(code, frame)?;
                Err(String::from("the firmware says that something is badly wrong"))
            }
            0x33 => Ok(Value::Integer(self.machine.clock())),
            other => Err(format!("an instruction there isn't (5b {other:02x})")),
        }
    }
}
