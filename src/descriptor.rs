// ============================================================
// descriptor.rs
// Writing to whatever a descriptor is, and waiting until it's ready: the
// part that's the same whichever system the program is for.
// ============================================================

use crate::error::Error;
use crate::scheduler::{self, with_kernel_page_table};
use crate::{file, process};

/// After `fd` said it would block: the first time, arm a wait on it and
/// return so the caller tries once more (anything that happened before
/// the wait was armed would otherwise be missed); after that, sleep until
/// it's woken.
pub fn sleep_on_fd(fd: u64, wait: &mut Option<scheduler::Wait>) {
    match wait {
        Some(wait) => wait.sleep(),
        None => {
            let channel = with_kernel_page_table(|| file::wait_channel(fd));
            *wait = Some(scheduler::Wait::new(channel.as_slice(), None));
        }
    }
}

/// Write bytes already in kernel memory to `fd`, all of them unless an
/// error stops it partway (then the count so far, or the error if none).
/// Waits while a pipe is full. `no_reader` is called if there's nobody left
/// to read it, before that fails.
pub fn write(fd: u64, bytes: &[u8], no_reader: &mut dyn FnMut()) -> Result<usize, Error> {
    let mut done = 0;
    let mut wait = None;
    while done < bytes.len() {
        let written = match with_kernel_page_table(|| file::write(fd, &bytes[done..])) {
            Ok(file::Written::Count(count)) => Ok(Some(count)),
            // With TOSTOP set, a background job writing stops (SIGTTOU).
            Ok(file::Written::ToTerminal) => process::terminal_access(fd, process::TerminalUse::Write)
                .and_then(|()| with_kernel_page_table(|| file::write_terminal(fd, &bytes[done..]))),
            Err(errno) => Err(errno),
        };
        match written {
            Ok(Some(count)) => done += count,
            Ok(None) => {
                print_bytes(&bytes[done..]);
                done = bytes.len();
            }
            Err(Error::MustWait) => {
                if done > 0 {
                    return Ok(done);
                }
                if with_kernel_page_table(|| file::nonblocking(fd)) {
                    return Err(Error::WouldWait);
                }
                if process::interrupted() {
                    return Err(Error::InterruptedEarly); // whether it starts over is the system's to say
                }
                sleep_on_fd(fd, &mut wait);
            }
            Err(errno) => {
                if errno == Error::NoReader {
                    no_reader();
                }
                return if done > 0 { Ok(done) } else { Err(errno) };
            }
        }
    }
    Ok(done)
}

/// Print raw bytes. Linux writes bytes, not text, so invalid UTF-8 can't
/// be refused the way Velora's own `write` does; it's shown as U+FFFD
/// (which the VGA writer draws as its placeholder block).
fn print_bytes(bytes: &[u8]) {
    // UTF-8, decoded by the screen itself, so a character split between
    // two writes still comes out whole.
    use crate::tty::{CONSOLE, ONLCR, OPOST};
    let newline_returns = CONSOLE.termios().oflag & (OPOST | ONLCR) == OPOST | ONLCR;
    crate::vga_buffer::write_bytes(bytes, newline_returns);
    // A query (where's the cursor?) is answered on the terminal's input.
    if let Some((reply, len)) = crate::vga_buffer::take_report() {
        for &byte in &reply[..len] {
            crate::tty::input(byte);
        }
    }
}
