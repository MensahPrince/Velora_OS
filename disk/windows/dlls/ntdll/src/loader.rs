// ============================================================
// loader.rs
// Starting a program.
//
// The kernel maps the program and this DLL, and starts LdrInitializeThunk
// here. That loads the DLLs the program names, and the ones those name;
// corrects the addresses in any that couldn't have the place they were made
// for; fills in where each function they import is; calls each DLL's own
// start; and then starts the program.
//
// Everything in a file is an offset from where the image is. They're all
// checked against its size, so a damaged file gets a message, not a crash.
// ============================================================

use crate::calls::{NtProtectVirtualMemory, NtVeloraMapDll};
use crate::heap;
use crate::message::{Text, end, give_up};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::c_void;
use nt::{Peb, Status, THIS_PROCESS, UnicodeString, page};

unsafe extern "C" {
    /// The linker's: where this DLL is.
    static __ImageBase: u8;
}

/// The longest name of a DLL that's looked for.
const LONGEST_NAME: usize = 255;

/// Entries of the optional header's table of what else is in the image.
const EXPORTS: u32 = 0;
const IMPORTS: u32 = 1;
const RELOCATIONS: u32 = 5;
const THREAD_LOCALS: u32 = 9;

/// Numbers that can be read from any bytes at all.
trait Number: Copy {}
impl Number for u16 {}
impl Number for u32 {}
impl Number for u64 {}

/// A program or DLL in memory.
struct Module {
    base: *mut u8,
    size: u32,
    /// Where its optional header is.
    optional: u32,
    name: Vec<u8>,
}

/// A part of an image: where it is, and its size.
#[derive(Clone, Copy)]
struct Part {
    at: u32,
    size: u32,
}

impl Module {
    fn new(base: *mut u8, name: &[u8]) -> Module {
        let mut module = Module { base, size: 0x1000, optional: 0, name: name.to_vec() };
        // The kernel has checked these headers, or it wouldn't be mapped.
        module.optional = module.read::<u32>(0x3C) + 24;
        module.size = module.read(module.optional + 56);
        module
    }

    fn damaged(&self) -> ! {
        give_up(Status::INVALID_IMAGE_FORMAT, format_args!("{}: the file is damaged", Text(&self.name)))
    }

    /// Where `size` bytes at `at` are.
    fn place(&self, at: u32, size: usize) -> *mut u8 {
        if at as usize + size > self.size as usize {
            self.damaged();
        }
        // SAFETY: that's within the image.
        unsafe { self.base.add(at as usize) }
    }

    fn read<T: Number>(&self, at: u32) -> T {
        // SAFETY: within the image, and any bytes make a number. (Pages no
        // section has aren't mapped. Reading those still ends the program.)
        unsafe { self.place(at, size_of::<T>()).cast::<T>().read_unaligned() }
    }

    /// Only for between `unlock` and locking it again.
    fn write(&self, at: u32, value: u64) {
        // SAFETY: as above.
        unsafe { self.place(at, 8).cast::<u64>().write_unaligned(value) }
    }

    /// The text at `at`, up to its NUL.
    fn text(&self, at: u32) -> &[u8] {
        let mut length = 0;
        while self.read_byte(at, length) != 0 {
            length += 1;
        }
        // SAFETY: all of it was just read, and nobody changes names.
        unsafe { core::slice::from_raw_parts(self.place(at, length), length) }
    }

    fn read_byte(&self, at: u32, further: usize) -> u8 {
        // SAFETY: as in `read`.
        unsafe { *self.place(at, further + 1).add(further) }
    }

    /// Entry `which` of the table of what else is in it, if it has that.
    fn part(&self, which: u32) -> Option<Part> {
        if which >= self.read::<u32>(self.optional + 108) {
            return None;
        }
        let entry = self.optional + 112 + which * 8;
        let part = Part { at: self.read(entry), size: self.read(entry + 4) };
        (part.at != 0 && part.size != 0).then_some(part)
    }

    /// Where its own code starts, if it has a start.
    fn entry(&self) -> Option<*mut u8> {
        let at: u32 = self.read(self.optional + 16);
        (at != 0).then(|| self.place(at, 1))
    }

    /// Let every section be written, or give each the protection its header
    /// says again.
    fn unlock(&self, writable: bool) {
        let file_header = self.optional - 20;
        let first = self.optional + self.read::<u16>(file_header + 16) as u32;
        for i in 0..self.read::<u16>(file_header + 2) as u32 {
            let section = first + i * 40;
            let flags: u32 = self.read(section + 36);
            let mut size = self.read::<u32>(section + 8) as u64;
            if size == 0 {
                size = self.read::<u32>(section + 16) as u64;
            }
            if flags >> 31 != 0 || size == 0 {
                continue; // always writable, or nothing there
            }
            let protection = match (writable, flags & 0x2000_0000 != 0) {
                (true, _) => page::READWRITE,
                (false, true) => page::EXECUTE_READ,
                (false, false) => page::READONLY,
            };
            let mut address = self.place(self.read(section + 12), size as usize);
            let mut old = 0;
            // SAFETY: only this image's own pages change. None of it runs yet.
            let status = unsafe { NtProtectVirtualMemory(THIS_PROCESS, &mut address, &mut size, protection, &mut old) };
            if !status.worked() {
                give_up(status, format_args!("{}: can't change its memory's protection", Text(&self.name)));
            }
        }
    }

    /// The image isn't where it was made for, but `distance` from there. A
    /// list in it says which places hold addresses, and each has to move by
    /// as much.
    fn relocate(&self, distance: u64) {
        let Some(list) = self.part(RELOCATIONS) else { return };
        // A block for each page: its offset, the block's size, and 16 bits
        // for each place, 4 of them what kind it is and 12 where in the page.
        let mut done = 0;
        while list.size - done >= 8 {
            let block = list.at + done;
            let (page, size): (u32, u32) = (self.read(block), self.read(block + 4));
            if size < 8 || size > list.size - done {
                break;
            }
            for i in 0..(size - 8) / 2 {
                let place: u16 = self.read(block + 8 + i * 2);
                let at = page.saturating_add(place as u32 & 0xFFF);
                match place >> 12 {
                    0 => {} // only fills up the block
                    10 => self.write(at, self.read::<u64>(at).wrapping_add(distance)), // a 64-bit address
                    _ => give_up(
                        Status::INVALID_IMAGE_FORMAT,
                        format_args!("{}: has an address of a kind that x86-64 doesn't", Text(&self.name)),
                    ),
                }
            }
            done += size;
        }
    }
}

/// How a program says which function it wants.
#[derive(Clone, Copy)]
enum Wanted<'a> {
    Name(&'a [u8]),
    Number(u32),
}

/// What's been loaded so far.
struct Loader {
    /// In the order they were loaded: ntdll, the program, and its DLLs.
    modules: Vec<Rc<Module>>,
    /// The DLLs, each after the ones it needs: the order they start in.
    ready: Vec<Rc<Module>>,
}

impl Loader {
    fn add(&mut self, base: *mut u8, name: &[u8]) -> Rc<Module> {
        let module = Rc::new(Module::new(base, name));
        self.modules.push(module.clone());
        module
    }

    /// The address of a function (or variable) `module` exports, or None if
    /// there isn't one.
    fn find(&mut self, module: &Rc<Module>, wanted: Wanted, depth: u32) -> Option<*mut u8> {
        let exports = module.part(EXPORTS)?;
        let field = |at: u32| -> u32 { module.read(exports.at + at) };
        let (first, functions, names) = (field(16), field(20), field(24));
        let (addresses, name_table, indexes) = (field(28), field(32), field(36));
        let entry = |table: u32, index: u32, size: u32| -> u32 {
            index.checked_mul(size).and_then(|at| table.checked_add(at)).unwrap_or_else(|| module.damaged())
        };
        let index = match wanted {
            Wanted::Number(number) => number.checked_sub(first)?,
            Wanted::Name(name) => {
                // They're in order.
                let (mut low, mut high) = (0, names);
                loop {
                    if low >= high {
                        return None;
                    }
                    let middle = low + (high - low) / 2;
                    match module.text(module.read(entry(name_table, middle, 4))).cmp(name) {
                        core::cmp::Ordering::Less => low = middle + 1,
                        core::cmp::Ordering::Greater => high = middle,
                        core::cmp::Ordering::Equal => break module.read::<u16>(entry(indexes, middle, 2)) as u32,
                    }
                }
            }
        };
        if index >= functions {
            return None;
        }
        let found: u32 = module.read(entry(addresses, index, 4));
        if found == 0 {
            return None;
        }
        if found < exports.at || found - exports.at >= exports.size {
            return Some(module.place(found, 1));
        }

        // An address within the table itself is the name of the real one, in
        // another DLL: "DLL.Function" or "DLL.#5".
        if depth == 8 {
            return None; // going round in circles
        }
        let forward = module.text(found);
        let dot = forward.iter().rposition(|&c| c == b'.')?;
        let mut dll = forward[..dot].to_vec();
        dll.extend(b".dll");
        let other = self.load(&dll, &module.name);
        let wanted = match &forward[dot + 1..] {
            [b'#', digits @ ..] => Wanted::Number(core::str::from_utf8(digits).ok()?.parse().ok()?),
            name => Wanted::Name(name),
        };
        self.find(&other, wanted, depth + 1)
    }

    /// Fill in the addresses of everything `module` uses from DLLs.
    fn import(&mut self, module: &Rc<Module>) {
        let Some(imports) = module.part(IMPORTS) else { return };
        // For each DLL: a list of what's wanted, the DLL's name, and the list
        // to put the addresses in, which starts as a copy of the first.
        let mut dll = imports.at;
        while module.read::<u32>(dll + 12) != 0 {
            let from = self.load(module.text(module.read(dll + 12)), &module.name);
            let mut address: u32 = module.read(dll + 16);
            let mut list: u32 = module.read(dll);
            if list == 0 {
                list = address;
            }
            loop {
                let entry: u64 = module.read(list);
                if entry == 0 {
                    break;
                }
                let wanted = if entry >> 63 != 0 {
                    Wanted::Number(entry as u32 & 0xFFFF)
                } else {
                    // Before the name is a guess at where it is in the DLL's list.
                    Wanted::Name(module.text((entry as u32).saturating_add(2)))
                };
                let Some(found) = self.find(&from, wanted, 0) else { missing(module, &from, wanted) };
                module.write(address, found as u64);
                // Neither can wrap around: both were within the image.
                list += 8;
                address += 8;
            }
            dll += 20;
        }
    }

    /// Make an image that's been mapped ready to run.
    fn prepare(&mut self, module: &Rc<Module>) {
        if module.part(THREAD_LOCALS).is_some() {
            give_up(
                Status::NOT_SUPPORTED,
                format_args!(
                    "{}: uses thread-local variables, which Velora doesn't have for Windows programs yet",
                    Text(&module.name)
                ),
            );
        }
        let made_for: u64 = module.read(module.optional + 24);
        let distance = (module.base as u64).wrapping_sub(made_for);
        module.unlock(true);
        if distance != 0 {
            module.relocate(distance);
        }
        self.import(module);
        module.unlock(false);
    }

    /// The DLL called `name`, loaded and prepared if it isn't yet. If two
    /// need each other, the first is found here before it's quite ready, as
    /// on Windows.
    fn load(&mut self, name: &[u8], needed_by: &[u8]) -> Rc<Module> {
        // The program itself is no DLL, whatever it's called. Names are the
        // same in capitals or not.
        let loaded = self.modules.iter().enumerate().find(|(i, module)| *i != 1 && module.name.eq_ignore_ascii_case(name));
        if let Some((_, module)) = loaded {
            return module.clone();
        }
        let mut base = core::ptr::null_mut();
        let status = if name.len() > LONGEST_NAME {
            Status::OBJECT_NAME_NOT_FOUND
        } else {
            let mut wide: Vec<u16> = name.iter().map(|&c| c as u16).collect();
            let length = wide.len() as u16 * 2;
            let string = UnicodeString { length, maximum_length: length, buffer: wide.as_mut_ptr() };
            // SAFETY: the string is as long as it says.
            unsafe { NtVeloraMapDll(&string, &mut base) }
        };
        let (name_text, needed_by) = (Text(name), Text(needed_by));
        match status {
            Status::SUCCESS => {}
            Status::OBJECT_NAME_NOT_FOUND => {
                give_up(Status::DLL_NOT_FOUND, format_args!("{needed_by}: needs {name_text}, which isn't here"))
            }
            _ => give_up(status, format_args!("{needed_by}: needs {name_text}, which can't be loaded (error {:#x})", status.0)),
        }
        let module = self.add(base, name);
        self.prepare(&module);
        self.ready.push(module.clone());
        module
    }
}

fn missing(module: &Module, from: &Module, wanted: Wanted) -> ! {
    let (name, dll) = (Text(&module.name), Text(&from.name));
    match wanted {
        Wanted::Name(function) => give_up(
            Status::ENTRYPOINT_NOT_FOUND,
            format_args!("{name}: needs {} from {dll}, which isn't in it", Text(function)),
        ),
        Wanted::Number(number) => give_up(
            Status::ORDINAL_NOT_FOUND,
            format_args!("{name}: needs function number {number} from {dll}, which isn't in it"),
        ),
    }
}

// ------------------------------------------------------------
// Starting and ending
// ------------------------------------------------------------

const PROCESS_DETACH: u32 = 0;
const PROCESS_ATTACH: u32 = 1;

/// The DLLs in the order they start in, and how many of them have.
struct Running {
    dlls: Vec<Rc<Module>>,
    started: usize,
}

struct Global(UnsafeCell<Running>);
// SAFETY: a process has one thread. (When it can have more, this needs the
// lock Windows calls the loader lock.)
unsafe impl Sync for Global {}
static RUNNING: Global = Global(UnsafeCell::new(Running { dlls: Vec::new(), started: 0 }));

/// Look at or change it. `f` mustn't call a DLL, which may end the process
/// and so come back here.
fn running<R>(f: impl FnOnce(&mut Running) -> R) -> R {
    // SAFETY: one thread, and `f` doesn't get here again.
    f(unsafe { &mut *RUNNING.0.get() })
}

/// Tell a DLL that the process starts or ends. False if it says it can't.
fn call_dll(module: &Module, reason: u32) -> bool {
    let Some(entry) = module.entry() else { return true };
    // SAFETY: what a DLL's start is, by definition. The last argument says
    // it's the whole process.
    unsafe {
        let start: extern "system" fn(*mut u8, u32, *mut c_void) -> i32 = core::mem::transmute(entry);
        start(module.base, reason, 1 as *mut c_void) != 0
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlExitUserProcess(status: Status) -> ! {
    // The last to start is the first to end. One that ends the process
    // itself, from here, isn't called again.
    while let Some(dll) = running(|running| {
        running.started = running.started.checked_sub(1)?;
        Some(running.dlls[running.started].clone())
    }) {
        call_dll(&dll, PROCESS_DETACH);
    }
    end(status)
}

/// The program's file name, for messages.
fn program_name() -> Vec<u8> {
    // SAFETY: the kernel made the string, as long as it says.
    let path = unsafe {
        let path = &(*nt::parameters()).image_path_name;
        core::slice::from_raw_parts(path.buffer, path.length as usize / 2)
    };
    let from = path.iter().rposition(|&unit| unit == b'\\' as u16).map_or(0, |at| at + 1);
    path[from..].iter().map(|&unit| if unit < 128 { unit as u8 } else { b'?' }).collect()
}

/// Where the process starts.
#[unsafe(no_mangle)]
pub extern "system" fn LdrInitializeThunk() -> ! {
    let peb = nt::peb();
    heap::make_process_heap();
    let mut loader = Loader { modules: Vec::new(), ready: Vec::new() };
    loader.add(&raw const __ImageBase as *mut u8, b"ntdll.dll");
    // SAFETY: the kernel filled it in.
    let program = loader.add(unsafe { (*peb).image_base_address }, &program_name());
    loader.prepare(&program);
    running(|running| running.dlls = loader.ready);
    while let Some(dll) = running(|running| {
        let dll = running.dlls.get(running.started)?.clone();
        running.started += 1;
        Some(dll)
    }) {
        if !call_dll(&dll, PROCESS_ATTACH) {
            let (program, dll) = (Text(&program.name), Text(&dll.name));
            give_up(Status::DLL_INIT_FAILED, format_args!("{program}: {dll} couldn't start"));
        }
    }
    let Some(entry) = program.entry() else { program.damaged() };
    // SAFETY: that's what the file says its start is.
    let start: extern "system" fn(*mut Peb) -> Status = unsafe { core::mem::transmute(entry) };
    RtlExitUserProcess(start(peb))
}
