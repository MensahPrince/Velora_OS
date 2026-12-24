// ============================================================
// start.rs
// Starting a C program, which asks for its arguments and environment here,
// and ending it.
// ============================================================

use crate::kernel32::{ExitProcess, GetCommandLineW};
use crate::{descriptor, signals, stream, text};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::{CStr, c_char, c_void};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

// Variables that programs use by these names. They're C's `int`s and strings.
#[unsafe(no_mangle)]
pub static mut __argc: i32 = 0;
#[unsafe(no_mangle)]
pub static mut __argv: *mut *mut c_char = null_mut();
#[unsafe(no_mangle)]
pub static mut _environ: *mut *mut c_char = null_mut();
#[unsafe(no_mangle)]
pub static mut __initenv: *mut *mut c_char = null_mut();
/// The command line.
#[unsafe(no_mangle)]
pub static mut _acmdln: *mut c_char = null_mut();
/// How files are opened if the program doesn't say.
#[unsafe(no_mangle)]
pub static mut _fmode: i32 = 0;
#[unsafe(no_mangle)]
pub static mut _commode: i32 = 0;

/// A string C can have for good.
fn c_string(text: impl IntoIterator<Item = u8>) -> *mut c_char {
    let bytes: Vec<u8> = text.into_iter().chain([0]).collect();
    Box::leak(bytes.into_boxed_slice()).as_mut_ptr().cast()
}

/// A list of them, with a NULL at the end.
fn c_strings(texts: impl IntoIterator<Item = Vec<u8>>) -> *mut *mut c_char {
    let list: Vec<_> = texts.into_iter().map(c_string).chain([null_mut()]).collect();
    Box::leak(list.into_boxed_slice()).as_mut_ptr()
}

/// Split the command line into words as Microsoft's C library does. The other
/// way round is `command_line`, in the kernel's src/personality/windows/mod.rs.
fn split(line: &[u8]) -> Vec<Vec<u8>> {
    let is_space = |c: &u8| matches!(c, b' ' | b'\t');
    // The program's name comes first, where only quotes mean anything.
    let mut quoted = false;
    let end = line.iter().position(|c| {
        quoted ^= *c == b'"';
        !quoted && is_space(c)
    });
    let (name, mut rest) = line.split_at(end.unwrap_or(line.len()));
    let mut words = alloc::vec![name.iter().copied().filter(|&c| c != b'"').collect::<Vec<u8>>()];

    loop {
        let start = rest.iter().position(|c| !is_space(c));
        let Some(start) = start else { return words };
        rest = &rest[start..];
        let mut word = Vec::new();
        let (mut quoted, mut backslashes) = (false, 0);
        let mut at = 0;
        while let Some(&c) = rest.get(at) {
            if is_space(&c) && !quoted {
                break;
            }
            at += 1;
            if c == b'"' {
                // Of backslashes just before a quote, two are one, and one
                // left over makes the quote an ordinary character.
                word.truncate(word.len() - backslashes / 2);
                if backslashes % 2 == 1 {
                    *word.last_mut().unwrap() = b'"';
                } else if quoted && rest.get(at) == Some(&b'"') {
                    word.push(b'"');
                    at += 1;
                } else {
                    quoted = !quoted;
                }
                backslashes = 0;
                continue;
            }
            backslashes = if c == b'\\' { backslashes + 1 } else { 0 };
            word.push(c);
        }
        words.push(word);
        rest = &rest[at..];
    }
}

pub fn set_up() {
    // SAFETY: the kernel made the command line and the environment, each with
    // its end marked, and nothing else runs yet.
    unsafe {
        let line = GetCommandLineW();
        let line = String::from_utf16_lossy(core::slice::from_raw_parts(line, text::wcslen(line)));
        let words = split(line.as_bytes());
        _acmdln = c_string(line.bytes());
        __argc = words.len() as i32;
        __argv = c_strings(words);

        let mut variables = Vec::new();
        let mut at: *const u16 = (*nt::parameters()).environment;
        while !at.is_null() && *at != 0 {
            let length = text::wcslen(at);
            variables.push(String::from_utf16_lossy(core::slice::from_raw_parts(at, length)).into_bytes());
            at = at.add(length + 1);
        }
        _environ = c_strings(variables);
        __initenv = _environ;
    }
}

/// `expand`, for turning `*.c` into names of files, does nothing yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __getmainargs(
    argc: *mut i32,
    argv: *mut *mut *mut c_char,
    environment: *mut *mut *mut c_char,
    _expand: i32,
    _information: *mut c_void,
) -> i32 {
    // SAFETY: the caller's.
    unsafe {
        *argc = __argc;
        *argv = __argv;
        *environment = _environ;
    }
    0
}

/// Names are the same in capitals or not, as on Windows.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getenv(name: *const c_char) -> *mut c_char {
    // SAFETY: the caller's string, and the list made above.
    unsafe {
        let name = CStr::from_ptr(name).to_bytes();
        let mut entry = _environ;
        while !(*entry).is_null() {
            let variable = CStr::from_ptr(*entry).to_bytes();
            if variable.get(name.len()) == Some(&b'=') && variable[..name.len()].eq_ignore_ascii_case(name) {
                return (*entry).add(name.len() + 1);
            }
            entry = entry.add(1);
        }
    }
    null_mut()
}

type Function = extern "C" fn();

/// Call each function in a list, but for the NULLs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _initterm(mut from: *const Option<Function>, to: *const Option<Function>) {
    while from < to {
        // SAFETY: the caller's list.
        unsafe {
            if let Some(function) = *from {
                function();
            }
            from = from.add(1);
        }
    }
}

struct Global(UnsafeCell<Vec<Function>>);
// SAFETY: a process has one thread. (With more, this needs a lock.)
unsafe impl Sync for Global {}
/// What to call at the end, the last first.
static AT_EXIT: Global = Global(UnsafeCell::new(Vec::new()));
/// The end has been seen to.
static ENDED: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
pub extern "C" fn atexit(function: Function) -> i32 {
    // SAFETY: one thread, and nothing keeps a reference.
    unsafe { (*AT_EXIT.0.get()).push(function) };
    0
}

/// All there is to do at the end, without ending.
#[unsafe(no_mangle)]
pub extern "C" fn _cexit() {
    ENDED.store(true, Relaxed);
    // One may add another, or end the program itself.
    // SAFETY: as in atexit.
    while let Some(function) = unsafe { (*AT_EXIT.0.get()).pop() } {
        function();
    }
    stream::flush_all();
}

#[unsafe(no_mangle)]
pub extern "C" fn exit(code: i32) -> ! {
    _cexit();
    ExitProcess(code as u32)
}

/// End without any of that.
pub fn end_now(code: i32) -> ! {
    ENDED.store(true, Relaxed);
    ExitProcess(code as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn _exit(code: i32) -> ! {
    end_now(code)
}

/// The process ends. If the program did that without asking here, its output
/// still gets written.
pub fn process_ends() {
    if !ENDED.load(Relaxed) {
        _cexit();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn abort() -> ! {
    descriptor::say(b"\nabnormal program termination\n");
    signals::raise(signals::SIGABRT);
    end_now(3)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _assert(what: *const c_char, file: *const c_char, line: u32) -> ! {
    // SAFETY: the caller's strings.
    let (what, file) = unsafe { (CStr::from_ptr(what), CStr::from_ptr(file)) };
    let (what, file) = (what.to_string_lossy(), file.to_string_lossy());
    descriptor::say(alloc::format!("Assertion failed: {what}, file {file}, line {line}\n").as_bytes());
    abort()
}

/// A program can't start: `number` says why.
#[unsafe(no_mangle)]
pub extern "C" fn _amsg_exit(number: i32) -> ! {
    descriptor::say(alloc::format!("\nruntime error R60{number:02}\n").as_bytes());
    end_now(255)
}

/// Whether it's for the console or has windows, which makes no difference yet.
#[unsafe(no_mangle)]
pub extern "C" fn __set_app_type(_kind: i32) {}

/// What to call for errors in maths functions, of which there are none yet.
#[unsafe(no_mangle)]
pub extern "C" fn __setusermatherr(_function: *mut c_void) {}

/// The library's own locks. (With more than one thread, these have to lock.)
#[unsafe(no_mangle)]
pub extern "C" fn _lock(_which: i32) {}

#[unsafe(no_mangle)]
pub extern "C" fn _unlock(_which: i32) {}

/// Finds what's to handle an exception in C code. Programs name it in their
/// tables, but nothing calls it until there are exceptions. 1: look further.
#[unsafe(no_mangle)]
pub extern "C" fn __C_specific_handler(_: *mut c_void, _: *mut c_void, _: *mut c_void, _: *mut c_void) -> i32 {
    1
}
