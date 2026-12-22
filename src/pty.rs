// ============================================================
// pty.rs
// Pseudo-terminals: terminals with a program at the other end instead of
// a keyboard and a screen. Opening /dev/ptmx makes one. Whoever opened it
// has the *master*: what it writes is typed on the terminal, and what it
// reads is what the terminal shows. The terminal itself, the *slave*, is
// /dev/pts/N, which programs use like any other (src/tty.rs does the line
// editing, Ctrl+C and the rest for both kinds).
//
// - Opening the slave fails with DeviceFailed until the master has unlocked it
//   (TIOCSPTLCK, `unlockpt`).
// - When the last slave closes, the master reads what's left and then gets
//   DeviceFailed, until a slave is opened again.
// - When the master closes, the terminal is hung up: its name goes, reads
//   from it give end of file and everything else DeviceFailed, and the leader of
//   the session it controls gets SIGHUP.
//
// The behaviour is Linux's (pty(7), and drivers/tty/pty.c as a reference);
// the code is Velora's own. Not here: packet mode (TIOCPKT) and BSD-style
// /dev/ptyXX.
//
// Terminals live on the kernel heap, so everything here needs the
// kernel's page table. Locks are held with interrupts off, never while
// sending a signal or waking anyone. The terminal's own (`Tty`) comes
// before its pty's `Side`.
// ============================================================

use crate::error::Error;
use crate::ext2::{self, Inode};
use crate::file::{self, EventCounts, PollStatus};
use crate::scheduler;
use crate::signal::{self, SIGCONT, SIGHUP};
use crate::tty::{self, Action, Echo, Terminal, Termios};
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

/// How many there can be at once (Linux's kernel.pty.max is 4096). One
/// more is DiskFull.
const MAX_PTYS: usize = 256;

/// How much the slave can write before the master reads any of it.
const OUTPUT_CAPACITY: usize = 8192;
/// How much more echoes may add: nobody waits for room for those, so past
/// this they're dropped.
const ECHO_CAPACITY: usize = 2 * OUTPUT_CAPACITY;

/// The major device number of /dev/pts/N (N is the minor), and /dev/ptmx.
const SLAVE_MAJOR: u64 = 136;
pub const PTMX: u64 = file::makedev(5, 2);
/// The group terminals belong to: `tty` in /etc/group.
const TTY_GROUP: u32 = 5;

/// What makes a terminal a pty: its connection to the master.
pub struct Pty {
    /// N in /dev/pts/N.
    pub index: u32,
    side: Mutex<Side>,
}

struct Side {
    /// What the terminal shows, that the master hasn't read yet.
    output: VecDeque<u8>,
    /// The column the next character goes in.
    column: usize,
    /// How many times the slave is open.
    slaves: usize,
    /// The last slave was closed, and none opened since.
    closed: bool,
    /// The master is still open.
    master: bool,
    locked: bool,
    /// /dev/pts/N's owner, permissions and times.
    node: Inode,
    /// Counts for edge-triggered epoll: output arriving, output read by
    /// the master, and input read by the slave.
    shown: u64,
    drained: u64,
    taken: u64,
}

/// Every pty that's still open at either end.
static PTYS: Mutex<Vec<Weak<Terminal>>> = Mutex::new(Vec::new());

/// The ptys /dev/pts has.
pub fn all() -> Vec<Arc<Terminal>> {
    let all: Vec<Arc<Terminal>> = without_interrupts(|| PTYS.lock().iter().filter_map(Weak::upgrade).collect());
    all.into_iter().filter(|terminal| !terminal.hung_up()).collect()
}

/// /dev/pts/`index`.
pub fn find(index: u32) -> Option<Arc<Terminal>> {
    all().into_iter().find(|terminal| terminal.pty().is_some_and(|pty| pty.index == index))
}

impl Pty {
    fn with<R>(&self, f: impl FnOnce(&mut Side) -> R) -> R {
        without_interrupts(|| f(&mut self.side.lock()))
    }

    pub fn device(&self) -> u64 {
        file::makedev(SLAVE_MAJOR, self.index as u64)
    }

    pub fn node(&self) -> Inode {
        self.with(|side| side.node.clone())
    }

    /// Change its owner, permissions or times.
    pub fn set_node(&self, node: Inode) {
        self.with(|side| side.node = node)
    }

    /// The master is gone.
    pub fn hung_up(&self) -> bool {
        self.with(|side| !side.master)
    }

    pub fn lock(&self, locked: bool) {
        self.with(|side| side.locked = locked)
    }

    pub fn locked(&self) -> bool {
        self.with(|side| side.locked)
    }

    /// The slave read some input, so there's room for more.
    pub fn input_taken(&self) {
        self.with(|side| side.taken += 1)
    }

    pub fn output_drained(&self) -> u64 {
        self.with(|side| side.drained)
    }

    /// Whether the slave can write something.
    pub fn has_room(&self) -> bool {
        self.with(|side| side.output.len() < OUTPUT_CAPACITY)
    }

    /// Throw away what the master hasn't read.
    pub fn flush_output(&self) {
        self.with(|side| {
            side.output.clear();
            side.drained += 1;
        })
    }

    /// The slave writes: as much of `data` as there's room for. DeviceFailed if
    /// nobody's at the other end.
    pub fn show(&self, termios: &Termios, data: &[u8]) -> Result<usize, Error> {
        self.with(|side| {
            if !side.master {
                return Err(Error::DeviceFailed);
            }
            let mut count = 0;
            for &byte in data {
                if side.output.len() >= OUTPUT_CAPACITY {
                    break;
                }
                side.put(termios, byte);
                count += 1;
            }
            if count == 0 && !data.is_empty() {
                return Err(Error::MustWait);
            }
            side.shown += 1;
            Ok(count)
        })
    }
}

impl Side {
    /// Show one byte, changed as the terminal's output settings say.
    fn put(&mut self, termios: &Termios, byte: u8) {
        let on = |flag: u32| termios.oflag & (tty::OPOST | flag) == tty::OPOST | flag;
        let mut byte = byte;
        if termios.oflag & tty::OPOST != 0 {
            match byte {
                b'\n' => {
                    if on(tty::ONLCR) {
                        self.output.push_back(b'\r');
                        self.column = 0;
                    } else if on(tty::ONLRET) {
                        self.column = 0;
                    }
                }
                b'\r' if on(tty::ONOCR) && self.column == 0 => return,
                b'\r' if on(tty::OCRNL) => {
                    byte = b'\n';
                    if on(tty::ONLRET) {
                        self.column = 0;
                    }
                }
                b'\r' => self.column = 0,
                b'\t' => {
                    let spaces = 8 - self.column % 8;
                    self.column += spaces;
                    if on(tty::XTABS) {
                        self.output.extend(core::iter::repeat_n(b' ', spaces));
                        return;
                    }
                }
                0x08 => self.column = self.column.saturating_sub(1),
                _ if tty::is_control(byte) => {}
                _ => {
                    if on(tty::OLCUC) {
                        byte = byte.to_ascii_uppercase();
                    }
                    if !(termios.iflag & tty::IUTF8 != 0 && tty::is_continuation(byte)) {
                        self.column += 1;
                    }
                }
            }
        }
        self.output.push_back(byte);
    }
}

/// The master end, as a descriptor has it. Dropping it hangs up.
pub struct Master(pub Arc<Terminal>);

/// The slave end: one of however many times it's open.
pub struct Slave(pub Arc<Terminal>);

impl Master {
    /// A new pty, locked, belonging to the user and group given. DiskFull if
    /// there are too many.
    pub fn new(uid: u32) -> Result<Master, Error> {
        without_interrupts(|| {
            let mut ptys = PTYS.lock();
            ptys.retain(|terminal| terminal.strong_count() > 0);
            if ptys.len() >= MAX_PTYS {
                return Err(Error::DiskFull);
            }
            let taken = |index: u32| {
                ptys.iter().filter_map(Weak::upgrade).any(|terminal| terminal.pty().is_some_and(|pty| pty.index == index))
            };
            let index = (0..).find(|&index| !taken(index)).unwrap_or(0);
            let node = Inode::made_up(ext2::S_IFCHR | 0o620, (uid, TTY_GROUP), file::makedev(SLAVE_MAJOR, index as u64), file::now());
            let side = Side {
                output: VecDeque::new(),
                column: 0,
                slaves: 0,
                closed: false,
                master: true,
                locked: true,
                node,
                shown: 0,
                drained: 0,
                taken: 0,
            };
            let terminal = Terminal::new_pty(Pty { index, side: Mutex::new(side) });
            ptys.push(Arc::downgrade(&terminal));
            Ok(Master(terminal))
        })
    }

    fn pty(&self) -> &Pty {
        self.0.pty().expect("a master without a pty")
    }

    /// What the terminal shows. DeviceFailed once there's nothing left and the
    /// slave is closed.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let count = self.pty().with(|side| {
            if side.output.is_empty() {
                return Err(if side.closed { Error::DeviceFailed } else { Error::MustWait });
            }
            let count = side.output.len().min(buf.len());
            for (byte, from) in buf.iter_mut().zip(side.output.drain(..count)) {
                *byte = from;
            }
            side.drained += 1;
            Ok(count)
        })?;
        scheduler::wake(self.0.channel()); // room for a waiting writer
        Ok(count)
    }

    /// Type `data` on the terminal: as much as there's room for. It needn't
    /// be open: whoever opens it next finds what was typed.
    pub fn write(&self, data: &[u8]) -> Result<usize, Error> {
        let pty = self.pty();
        let mut done = 0;
        while done < data.len() {
            // Up to a key that sends a signal, which goes with no locks held.
            let action = self.0.with(|terminal| {
                pty.with(|side| {
                    while done < data.len() && terminal.has_room() {
                        let (termios, column) = (terminal.termios, side.column);
                        let mut show = |bytes: &[u8]| {
                            for &byte in bytes {
                                if side.output.len() < ECHO_CAPACITY {
                                    side.put(&termios, byte);
                                    side.shown += 1;
                                }
                            }
                        };
                        let action = terminal.receive(data[done], column, &mut Echo { out: &mut show });
                        done += 1;
                        if let Action::Signal(..) = action {
                            return Some(action);
                        }
                    }
                    None
                })
            });
            match action {
                Some(Action::Signal(group, signal)) => signal::send_to_group(group, signal),
                _ => break,
            }
        }
        if done == 0 && !data.is_empty() {
            return Err(Error::MustWait);
        }
        scheduler::wake(self.0.channel());
        Ok(done)
    }

    pub fn bytes_ready(&self) -> usize {
        self.pty().with(|side| side.output.len())
    }

    pub fn poll_status(&self) -> PollStatus {
        let room = self.0.with(|terminal| terminal.has_room());
        self.pty().with(|side| PollStatus {
            readable: !side.output.is_empty(),
            writable: room,
            hung_up: side.closed,
            events: EventCounts { input: side.shown, output: side.taken },
            ..PollStatus::default()
        })
    }
}

impl Drop for Master {
    fn drop(&mut self) {
        self.pty().with(|side| {
            side.master = false;
            side.output = VecDeque::new();
        });
        // Its session has no terminal now. The leader hears of it, and
        // the foreground group when the leader ends (`tty::leave`).
        let (session, group) = self.0.release();
        if session != 0 {
            tty::remember_group(session, group);
            for signal in [SIGHUP, SIGCONT] {
                scheduler::signal_pid(session, signal, signal::SigInfo::KERNEL);
            }
        }
        scheduler::wake(self.0.channel());
    }
}

impl Slave {
    /// Open the terminal: DeviceFailed while it's locked, NotFound if it has been
    /// hung up.
    pub fn open(terminal: Arc<Terminal>) -> Result<Slave, Error> {
        let pty = terminal.pty().ok_or(Error::NotFound)?;
        pty.with(|side| {
            if !side.master {
                return Err(Error::NotFound);
            }
            if side.locked {
                return Err(Error::DeviceFailed);
            }
            side.slaves += 1;
            side.closed = false;
            Ok(())
        })?;
        Ok(Slave(terminal))
    }
}

impl Drop for Slave {
    fn drop(&mut self) {
        let Some(pty) = self.0.pty() else { return };
        let last = pty.with(|side| {
            side.slaves -= 1;
            side.closed |= side.slaves == 0;
            if side.closed {
                side.shown += 1;
            }
            side.closed
        });
        if last {
            // Nobody's controlling terminal any more, as on Linux.
            self.0.release();
            scheduler::wake(self.0.channel());
        }
    }
}
