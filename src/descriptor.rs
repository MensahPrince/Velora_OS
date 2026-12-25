// ============================================================
// descriptor.rs
// Reading and writing whatever a descriptor is, and waiting until it's
// ready: the part that's the same whichever system the program is for.
// (Sockets are in src/socket.rs.)
// ============================================================

use crate::error::Error;
use crate::scheduler::{self, with_kernel_page_table};
use crate::user_copy::{copy_to_user, user_range_ok};
use crate::{file, process};

/// After `fd` said it would block: the first time, arm a wait on it and
/// return so the caller tries once more (anything that happened before
/// the wait was armed would otherwise be missed); after that, sleep until
/// it's woken.
pub fn sleep_on_fd(fd: u64, wait: &mut Option<scheduler::Wait>) {
    match wait {
        Some(wait) => {
            wait.until(with_kernel_page_table(|| file::due(fd)));
            wait.sleep();
        }
        None => {
            let channel = with_kernel_page_table(|| file::wait_channel(fd));
            *wait = Some(scheduler::Wait::new(channel.as_slice(), None));
        }
    }
}

/// Give what `file::open_handle` opened a descriptor. A FIFO opened only for
/// reading, or only for writing, waits first until somebody opens its other
/// end. InterruptedEarly if a signal comes instead.
pub fn finish_open(handle: file::Handle, flags: u64) -> Result<u64, Error> {
    let must_wait = || with_kernel_page_table(|| file::must_wait(&handle));
    if let Some(channel) = must_wait() {
        let armed = scheduler::Wait::new(&[channel], None);
        while must_wait().is_some() {
            if process::interrupted() {
                with_kernel_page_table(|| drop(handle));
                return Err(Error::InterruptedEarly);
            }
            armed.sleep();
        }
    }
    with_kernel_page_table(|| file::install(handle, flags))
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

/// Read from `fd` into `count` bytes of the program's memory at `buf`, and
/// return how many there were: 0 at the end. Waits for data on a pipe or
/// the terminal, unless the descriptor is non-blocking and the caller isn't
/// `patient`, and gives up with InterruptedEarly if a signal arrives
/// meanwhile.
///
/// From a pipe or the terminal it's one page at most, of whatever is there.
/// From a regular file it's as much as was asked for, up to the end of the
/// file, as Linux does (programs rely on it, though a short read is allowed).
pub fn read(fd: u64, buf: u64, count: u64, patient: bool) -> Result<u64, Error> {
    if count == 0 {
        return Ok(0);
    }
    if !user_range_ok(buf, count.min(4096) as usize, true) {
        return Err(Error::BadAddress);
    }
    // Read into a kernel buffer under the kernel's page table, then copy
    // out under the program's, a page at a time.
    let mut staged = [0u8; 4096];
    let first = count.min(4096) as usize;
    if with_kernel_page_table(|| file::terminal_of(fd).is_ok()) {
        // A background job reading the terminal stops (SIGTTIN) until `fg`.
        process::terminal_access(fd, process::TerminalUse::Read)?;
        let read = read_terminal(fd, &mut staged[..first], patient)?;
        copy_to_user(buf, &staged[..read]);
        return Ok(read as u64);
    }
    let mut wait = None;
    let read = loop {
        match with_kernel_page_table(|| file::read(fd, &mut staged[..first])) {
            Ok(read) => break read,
            Err(Error::MustWait) => {
                if !patient && with_kernel_page_table(|| file::nonblocking(fd)) {
                    return Err(Error::WouldWait);
                }
                if process::interrupted() {
                    return Err(Error::InterruptedEarly);
                }
                // Sleep outside the kernel's page table: whoever runs next
                // switches to their own, and this thread comes back under
                // its own.
                sleep_on_fd(fd, &mut wait);
            }
            Err(error) => return Err(error),
        }
    };
    copy_to_user(buf, &staged[..read]);
    let mut done = read as u64;
    if read < first || !with_kernel_page_table(|| file::is_regular_file(fd)) {
        return Ok(done);
    }
    // The rest of a regular file. No errors from here on: the first page
    // already succeeded.
    while done < count {
        let chunk = (count - done).min(4096) as usize;
        if !user_range_ok(buf + done, chunk, true) {
            break;
        }
        let Ok(read) = with_kernel_page_table(|| file::read(fd, &mut staged[..chunk])) else { break };
        copy_to_user(buf + done, &staged[..read]);
        done += read as u64;
        if read < chunk {
            break;
        }
    }
    Ok(done)
}

/// `read` from the terminal: waits as its VMIN and VTIME say (see
/// `tty::read`), with VTIME's timer running from now.
fn read_terminal(fd: u64, staged: &mut [u8], patient: bool) -> Result<usize, Error> {
    let flags = with_kernel_page_table(|| file::get_flags(fd))?;
    if flags & file::O_ACCMODE == file::O_WRONLY {
        return Err(Error::NotOpen);
    }
    let nonblocking = !patient && flags & file::O_NONBLOCK != 0;
    let started = crate::time::uptime_nanos();
    // The wait, and the deadline it was armed with: a raw read's deadline
    // moves as bytes arrive.
    let mut wait: Option<(scheduler::Wait, Option<u64>)> = None;
    loop {
        match with_kernel_page_table(|| file::read_terminal(fd, staged, started, nonblocking))? {
            // Hung up while this waited (a read that starts after that gets
            // end of file), as on Linux.
            crate::tty::Read::Done(0)
                if wait.is_some() && with_kernel_page_table(|| file::terminal_of(fd).is_ok_and(|t| t.hung_up())) =>
            {
                return Err(Error::DeviceFailed);
            }
            crate::tty::Read::Done(read) => return Ok(read),
            crate::tty::Read::Wait(deadline) => {
                if nonblocking {
                    return Err(Error::WouldWait);
                }
                if process::interrupted() {
                    return Err(Error::InterruptedEarly);
                }
                match &wait {
                    Some((armed, armed_deadline)) if *armed_deadline == deadline => armed.sleep(),
                    // Arm it, then look again: input that came before it
                    // was armed would otherwise be missed.
                    _ => {
                        let channel = with_kernel_page_table(|| file::wait_channel(fd));
                        wait = Some((scheduler::Wait::new(channel.as_slice(), deadline), deadline));
                    }
                }
            }
        }
    }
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
