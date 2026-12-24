// ============================================================
// personality/windows/console.rs
// The console, which is the terminal: its settings, in Windows' terms.
//
// The kernel has the ones that change what the keyboard does. The rest, and
// turning what's typed into what a Windows program expects to read, is in
// kernel32 (disk/windows/dlls/kernel32/src/console.rs).
// ============================================================

use super::{Failure, descriptor_of, read, write};
use crate::error::Error;
use crate::scheduler::with_kernel_page_table;
use crate::tty::{ECHO, ICANON, ISIG};
use crate::{file, process};

/// ENABLE_PROCESSED_INPUT: Ctrl+C ends the program.
const PROCESSED: u32 = 1;
/// ENABLE_LINE_INPUT: whole lines, not single keys.
const LINES: u32 = 2;
/// ENABLE_ECHO_INPUT: what's typed is shown.
const ECHOED: u32 = 4;

/// NtVeloraConsole(file, what, &value): 0 to get those three settings, 1 to
/// set them, 2 to forget what's been typed and not read. NotOpen, an
/// invalid handle, if it's not the console.
pub fn control(file: u64, what: u32, value: u64) -> Result<(), Failure> {
    let fd = descriptor_of(file).ok_or(Error::NotOpen)?;
    let on = |f: &mut dyn FnMut(&crate::tty::Terminal)| {
        with_kernel_page_table(|| file::terminal_of(fd).map(|terminal| f(&terminal))).map_err(|_| Error::NotOpen)
    };
    on(&mut |_| {})?;
    if what == 0 {
        let mut flags = 0;
        on(&mut |terminal| flags = terminal.termios().lflag)?;
        let mode = [(ISIG, PROCESSED), (ICANON, LINES), (ECHO, ECHOED)]
            .iter()
            .filter(|(flag, _)| flags & flag != 0)
            .fold(0, |mode, (_, setting)| mode | setting);
        return Ok(write(value, &mode.to_le_bytes())?);
    }
    let mode = if what == 1 { u32::from_le_bytes(read(value)?) } else { 0 };
    // A background job changing the terminal's settings stops, as on Linux.
    process::terminal_access(fd, process::TerminalUse::Configure)?;
    match what {
        1 => on(&mut |terminal| {
            let mut termios = terminal.termios();
            termios.set_lines(mode & LINES != 0);
            for (flag, setting) in [(ISIG, PROCESSED), (ECHO, ECHOED)] {
                termios.lflag = if mode & setting != 0 { termios.lflag | flag } else { termios.lflag & !flag };
            }
            terminal.set_termios(termios);
        })?,
        2 => on(&mut |terminal| terminal.flush_input())?,
        _ => return Err(Error::InvalidArgument.into()),
    }
    Ok(())
}
