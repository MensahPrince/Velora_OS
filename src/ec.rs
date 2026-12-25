// ============================================================
// ec.rs
// The "embedded controller": a small processor of its own on a laptop's
// board, which sees to the battery, the fans and the keyboard's special keys.
// The firmware's programs (aml.rs) ask it for one byte at a time, by two
// ports (the ACPI specification, 6.5, chapter 12). Most laptops have one, and
// they all speak like this.
//
// It isn't listened to: what it would like to tell by itself (a key, the lid)
// stays with the firmware.
// ============================================================

/// How it's reached.
pub trait Wires {
    fn status(&mut self) -> u8;
    fn command(&mut self, value: u8);
    fn read(&mut self) -> u8;
    fn write(&mut self, value: u8);
    /// Wait a moment. False once it has been long enough for anything, since
    /// `begin`.
    fn wait(&mut self) -> bool;
    fn begin(&mut self);
}

pub struct Controller<W: Wires> {
    pub wires: W,
    /// How often in a row it didn't answer.
    failures: u32,
}

/// In its status: there's a byte to read; it hasn't taken the last one yet.
const FULL: u8 = 1;
const BUSY: u8 = 1 << 1;
const READ: u8 = 0x80;
const WRITE: u8 = 0x81;
/// It may be in the middle of something else.
const TRIES: u32 = 3;
/// After so many failures it isn't asked any more: each costs time.
const PATIENCE: u32 = 5;

impl<W: Wires> Controller<W> {
    pub fn new(wires: W) -> Controller<W> {
        Controller { wires, failures: 0 }
    }

    pub fn read(&mut self, address: u8) -> Result<u8, &'static str> {
        self.again(|ec| {
            ec.send(READ, address)?;
            ec.until(FULL, FULL)?;
            Ok(ec.wires.read())
        })
    }

    pub fn write(&mut self, address: u8, value: u8) -> Result<(), &'static str> {
        self.again(|ec| {
            ec.send(WRITE, address)?;
            ec.wires.write(value);
            ec.until(BUSY, 0)
        })
    }

    fn again<T>(&mut self, mut act: impl FnMut(&mut Self) -> Result<T, &'static str>) -> Result<T, &'static str> {
        if self.failures >= PATIENCE {
            return Err("the embedded controller has stopped answering");
        }
        // Where nothing is, all bits are set.
        if self.wires.status() == 0xFF {
            self.failures = PATIENCE;
            return Err("there's no embedded controller");
        }
        let mut result = Err("");
        for _ in 0..TRIES {
            result = act(self);
            if result.is_ok() {
                self.failures = 0;
                return result;
            }
        }
        self.failures += 1;
        result
    }

    /// A command, and which byte it's about.
    fn send(&mut self, command: u8, address: u8) -> Result<(), &'static str> {
        self.until(BUSY, 0)?;
        // What's still there is from something that was given up.
        for _ in 0..16 {
            if self.wires.status() & FULL == 0 {
                break;
            }
            self.wires.read();
        }
        self.wires.command(command);
        self.until(BUSY, 0)?;
        self.wires.write(address);
        self.until(BUSY, 0)
    }

    fn until(&mut self, bits: u8, wanted: u8) -> Result<(), &'static str> {
        self.wires.begin();
        while self.wires.status() & bits != wanted {
            if !self.wires.wait() {
                return Err("the embedded controller doesn't answer");
            }
        }
        Ok(())
    }
}

/// One that needs a few looks at its status for everything, and doesn't
/// answer the first `deaf` commands.
#[cfg(test)]
struct Pretend {
    memory: [u8; 256],
    got: [u8; 3],
    count: usize,
    out: Option<u8>,
    slow: u32,
    deaf: u32,
    absent: bool,
    waited: u32,
    commands: u32,
}

#[cfg(test)]
impl Pretend {
    fn new() -> Controller<Pretend> {
        let memory = core::array::from_fn(|i| i as u8 ^ 0x5A);
        Controller::new(Pretend { memory, got: [0; 3], count: 0, out: Some(0xEE), slow: 0, deaf: 0, absent: false, waited: 0, commands: 0 })
    }

    fn take(&mut self, value: u8) {
        assert_eq!(self.slow, 0, "written to while it was busy");
        self.slow = 3;
        self.got[self.count.min(2)] = value;
        self.count += 1;
        match (self.got[0], self.count) {
            _ if self.deaf > 0 => {}
            (READ, 2) => self.out = Some(self.memory[self.got[1] as usize]),
            (WRITE, 3) => self.memory[self.got[1] as usize] = self.got[2],
            _ => {}
        }
    }
}

#[cfg(test)]
impl Wires for Pretend {
    fn status(&mut self) -> u8 {
        if self.absent {
            return 0xFF;
        }
        if self.slow > 0 {
            self.slow -= 1;
            return BUSY;
        }
        self.out.is_some() as u8 * FULL
    }
    fn command(&mut self, value: u8) {
        (self.count, self.out) = (0, None);
        self.commands += 1;
        self.deaf = self.deaf.saturating_sub(1);
        self.take(value);
    }
    fn read(&mut self) -> u8 {
        assert_eq!(self.slow, 0);
        self.out.take().expect("read with nothing there")
    }
    fn write(&mut self, value: u8) {
        self.take(value);
    }
    fn wait(&mut self) -> bool {
        self.waited += 1;
        self.waited < 100
    }
    fn begin(&mut self) {
        self.waited = 0;
    }
}

#[test_case]
fn asks_the_embedded_controller() {
    let mut ec = Pretend::new();
    for address in [0u8, 0x38, 0xFF] {
        assert_eq!(ec.read(address), Ok(address ^ 0x5A));
    }
    assert_eq!(ec.write(0x81, 7), Ok(()));
    assert_eq!((ec.read(0x81), ec.read(0x80)), (Ok(7), Ok(0x80 ^ 0x5A)));
}

#[test_case]
fn an_embedded_controller_that_does_not_answer() {
    // Once in a while: it's asked again.
    let mut ec = Pretend::new();
    ec.wires.deaf = 3;
    assert_eq!(ec.read(1), Ok(1 ^ 0x5A));
    // Never: it's left alone in the end.
    ec.wires.deaf = u32::MAX;
    (0..20).for_each(|_| assert!(ec.read(1).is_err()));
    assert_eq!(ec.wires.commands, 3 + PATIENCE * TRIES);
    let mut none = Pretend::new();
    none.wires.absent = true;
    assert!(none.read(1).is_err() && none.write(1, 1).is_err());
    assert_eq!(none.wires.commands, 0);
}
