// ============================================================
// loader.rs
// Starting a program.
//
// The kernel maps the program and this DLL, and starts LdrInitializeThunk
// here. That loads the DLLs the program names, and the ones those name;
// corrects the addresses in any that couldn't have the place they were made
// for; fills in where each function they import is; makes their thread-local
// variables; calls each DLL's own start; and then starts the program.
//
// Everything in a file is an offset from where the image is. They're all
// checked against its size, so a damaged file gets a message, not a crash.
// ============================================================

use crate::calls::{NtProtectVirtualMemory, NtTerminateProcess, NtVeloraMapDll};
use crate::locks::{self, RtlEnterCriticalSection, RtlLeaveCriticalSection};
use crate::threads::{self, RtlExitUserThread};
use crate::{fls, heap};
use crate::message::{Text, end, give_up};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::{Cell, UnsafeCell};
use core::ffi::c_void;
use core::ptr::null_mut;
use nt::{AnsiString, CriticalSection, Peb, Status, THIS_PROCESS, UnicodeString, page};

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
    is_program: bool,
    /// Where its list of functions to call before its start is, or 0.
    callbacks: Cell<u32>,
    /// It doesn't want to be told of threads.
    quiet: Cell<bool>,
}

/// A part of an image: where it is, and its size.
#[derive(Clone, Copy)]
struct Part {
    at: u32,
    size: u32,
}

impl Module {
    fn new(base: *mut u8, name: &[u8], is_program: bool) -> Module {
        let mut module = Module {
            base,
            size: 0x1000,
            optional: 0,
            name: name.to_vec(),
            is_program,
            callbacks: Cell::new(0),
            quiet: Cell::new(false),
        };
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
    fn write<T: Number>(&self, at: u32, value: T) {
        // SAFETY: as above.
        unsafe { self.place(at, size_of::<T>()).cast::<T>().write_unaligned(value) }
    }

    /// How far into the image an address is.
    fn offset(&self, address: u64) -> u32 {
        let offset = address.wrapping_sub(self.base as u64);
        if offset >= self.size as u64 {
            self.damaged();
        }
        offset as u32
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

    /// Whether it has thread-local variables. It's to be number `index` with
    /// them, which its code finds them by. Only between `unlock` and locking it
    /// again, and after its addresses are right.
    fn number_thread_locals(&self, index: u32) -> bool {
        let Some(Part { at, .. }) = self.part(THREAD_LOCALS) else { return false };
        let field = |offset: u32| -> u64 { self.read(at.saturating_add(offset)) };
        let (index_at, callbacks) = (field(16), field(24));
        if callbacks != 0 {
            self.callbacks.set(self.offset(callbacks));
        }
        if index_at != 0 {
            self.write(self.offset(index_at), index);
        }
        self.thread_locals();
        true
    }

    /// How its thread-local variables start: what's in the file, and then so
    /// many zeros. And what they have to be at a multiple of.
    fn thread_locals(&self) -> (&[u8], usize, usize) {
        let Some(Part { at, .. }) = self.part(THREAD_LOCALS) else { return (&[], 0, 1) };
        let (from, to): (u64, u64) = (self.read(at), self.read(at.saturating_add(8)));
        let (zeros, flags): (u32, u32) = (self.read(at.saturating_add(32)), self.read(at.saturating_add(36)));
        let first = match to.checked_sub(from) {
            None => self.damaged(),
            Some(0) => &[][..],
            Some(length) => {
                let length = usize::try_from(length).unwrap_or_else(|_| self.damaged());
                if length > self.size as usize {
                    self.damaged();
                }
                // SAFETY: within the image, and nobody changes it any more.
                unsafe { core::slice::from_raw_parts(self.place(self.offset(from), length), length) }
            }
        };
        // 1 for 1 byte, 2 for 2, 3 for 4 and so on. Blocks are at multiples of
        // 16 already.
        let alignment = match flags >> 20 & 15 {
            power @ 6..=14 => 1usize << (power - 1),
            _ => 16,
        };
        (first, zeros as usize, alignment)
    }

    /// Make a thread's own. The block they're in, and where in it they are.
    fn make_thread_locals(&self) -> [*mut u8; 2] {
        let (first, zeros, alignment) = self.thread_locals();
        let size = first.len() + zeros + alignment;
        // SAFETY: the block has room for `first` wherever in the first
        // `alignment` bytes it starts.
        unsafe {
            let block = heap::RtlAllocateHeap((*nt::peb()).process_heap, nt::heap::ZERO_MEMORY, size as u64);
            if block.is_null() {
                give_up(Status::NO_MEMORY, format_args!("{}: no memory for its thread-local variables", Text(&self.name)));
            }
            let place = block.add(block.align_offset(alignment));
            place.copy_from_nonoverlapping(first.as_ptr(), first.len());
            [block, place]
        }
    }

    /// Tell it that the process, or a thread, starts or ends. False if it says it
    /// can't.
    fn call(&self, reason: u32) -> bool {
        // First the functions its thread-local variables need.
        let mut callback = self.callbacks.get();
        while callback != 0 {
            let address: u64 = self.read(callback);
            if address == 0 {
                break;
            }
            // SAFETY: what they are, by definition.
            unsafe {
                let function: extern "system" fn(*mut u8, u32, *mut c_void) =
                    core::mem::transmute(self.place(self.offset(address), 1));
                function(self.base, reason, null_mut());
            }
            callback += 8; // within the image, or the read had failed
        }
        // Then its start. The program's own isn't called like this.
        let of_process = matches!(reason, PROCESS_ATTACH | PROCESS_DETACH);
        let quiet = self.is_program || !of_process && self.quiet.get();
        let Some(entry) = self.entry().filter(|_| !quiet) else { return true };
        // SAFETY: what a DLL's start is, by definition. The last argument says
        // that it was loaded with the program, or goes with it.
        unsafe {
            let start: extern "system" fn(*mut u8, u32, *mut c_void) -> i32 = core::mem::transmute(entry);
            start(self.base, reason, of_process as usize as *mut c_void) != 0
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
    /// The DLLs, each after the ones it needs, and the program: the order they
    /// start in.
    ready: Vec<Rc<Module>>,
    /// Those with thread-local variables, by their number with them.
    with_locals: Vec<Rc<Module>>,
    /// Everything's loaded, and nothing more can be.
    done: bool,
}

impl Loader {
    fn add(&mut self, base: *mut u8, name: &[u8], is_program: bool) -> Rc<Module> {
        let module = Rc::new(Module::new(base, name, is_program));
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
        let other = if self.done { self.loaded(&dll)? } else { self.load(&dll, &module.name) };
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
        let made_for: u64 = module.read(module.optional + 24);
        let distance = (module.base as u64).wrapping_sub(made_for);
        module.unlock(true);
        if distance != 0 {
            module.relocate(distance);
        }
        // Before its imports, which load others, so the program is number 0.
        if module.number_thread_locals(self.with_locals.len() as u32) {
            self.with_locals.push(module.clone());
        }
        self.import(module);
        module.unlock(false);
        self.ready.push(module.clone());
    }

    /// The DLL called `name`, if it's loaded. Names are the same in capitals or
    /// not, and the program itself is no DLL, whatever it's called.
    fn loaded(&self, name: &[u8]) -> Option<Rc<Module>> {
        self.modules.iter().find(|module| !module.is_program && module.name.eq_ignore_ascii_case(name)).cloned()
    }

    /// The DLL called `name`, loaded and prepared if it isn't yet. If two
    /// need each other, the first is found here before it's quite ready, as
    /// on Windows.
    fn load(&mut self, name: &[u8], needed_by: &[u8]) -> Rc<Module> {
        if let Some(module) = self.loaded(name) {
            return module;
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
        let module = self.add(base, name, false);
        self.prepare(&module);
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
const THREAD_ATTACH: u32 = 2;
const THREAD_DETACH: u32 = 3;

/// What's loaded, and how many of `ready` have started.
struct Running {
    loader: Loader,
    started: usize,
}

struct Global(UnsafeCell<Running>);
// SAFETY: only who has the loader's lock looks at it.
unsafe impl Sync for Global {}
static RUNNING: Global = Global(UnsafeCell::new(Running {
    loader: Loader { modules: Vec::new(), ready: Vec::new(), with_locals: Vec::new(), done: false },
    started: 0,
}));

struct LoaderLock(UnsafeCell<CriticalSection>);
// SAFETY: it's a lock.
unsafe impl Sync for LoaderLock {}
/// One thread at a time is started or ended, or looks for a module. DLLs are
/// called with it, and may do any of that themselves, so it's one that can be
/// taken again.
static LOADER_LOCK: LoaderLock = LoaderLock(UnsafeCell::new(CriticalSection::FREE));

/// With the lock until `f` is done, which may call DLLs.
fn locked<R>(f: impl FnOnce() -> R) -> R {
    // SAFETY: it's there for good.
    unsafe {
        RtlEnterCriticalSection(LOADER_LOCK.0.get());
        let result = f();
        RtlLeaveCriticalSection(LOADER_LOCK.0.get());
        result
    }
}

/// Look at or change it, with the lock. `f` mustn't call a DLL, which may come
/// back here.
fn running<R>(f: impl FnOnce(&mut Running) -> R) -> R {
    // SAFETY: only this thread has the lock, and `f` doesn't get here again.
    locked(|| f(unsafe { &mut *RUNNING.0.get() }))
}

/// Number `index` of those that have started.
fn started(index: usize) -> Option<Rc<Module>> {
    running(|running| running.loader.ready[..running.started].get(index).cloned())
}

/// Give this thread its own thread-local variables: the list of where each
/// module's are, and after that, of the blocks they're in.
fn make_thread_locals() {
    let mut list = running(|running| {
        let made: Vec<_> = running.loader.with_locals.iter().map(|module| module.make_thread_locals()).collect();
        made.iter().map(|made| made[1]).chain(made.iter().map(|made| made[0])).collect::<Vec<_>>().into_boxed_slice()
    });
    if !list.is_empty() {
        // SAFETY: the kernel made the thread's block. `free_thread_locals` frees
        // the list.
        unsafe { (*nt::teb()).thread_locals = list.as_mut_ptr() };
        core::mem::forget(list);
    }
}

fn free_thread_locals() {
    let count = running(|running| running.loader.with_locals.len());
    // SAFETY: `make_thread_locals` made it, for as many.
    unsafe {
        let list = core::mem::replace(&mut (*nt::teb()).thread_locals, null_mut());
        if !list.is_null() {
            let list = Box::from_raw(core::ptr::slice_from_raw_parts_mut(list, count * 2));
            for &block in &list[count..] {
                heap::RtlFreeHeap((*nt::peb()).process_heap, 0, block);
            }
        }
    }
}

/// A thread starts: this is for it to do before anything of the program's.
pub fn thread_starts() {
    locked(|| {
        make_thread_locals();
        let mut index = 0;
        while let Some(module) = started(index) {
            module.call(THREAD_ATTACH);
            index += 1;
        }
    });
}

/// It ends.
pub fn thread_ends() {
    locked(|| {
        let mut index = running(|running| running.started);
        while index > 0 {
            index -= 1;
            if let Some(module) = started(index) {
                module.call(THREAD_DETACH);
            }
        }
        free_thread_locals();
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlExitUserProcess(status: Status) -> ! {
    // Nobody else has these while the others are ended, so they aren't left
    // locked, with what's behind them half changed. This thread keeps the
    // first.
    // SAFETY: the lock is there for good, and the call touches no memory here.
    unsafe {
        RtlEnterCriticalSection(LOADER_LOCK.0.get());
        let end_others = || _ = NtTerminateProcess(null_mut(), status);
        threads::with_list_free(|| fls::with_slots_free(|| heap::with_heap_free(end_others)));
    }
    locks::only_this_thread(status);
    fls::end();
    // The last to start is the first to end, but for the program, which is
    // last both times. One that ends the process itself, from here, isn't
    // called again.
    let program = running(|running| {
        let last = running.started.checked_sub(1)?;
        let program = running.loader.ready[last].clone();
        program.is_program.then(|| {
            running.started = last;
            program
        })
    });
    while let Some(module) = running(|running| {
        running.started = running.started.checked_sub(1)?;
        Some(running.loader.ready[running.started].clone())
    }) {
        module.call(PROCESS_DETACH);
    }
    if let Some(program) = program {
        program.call(PROCESS_DETACH);
    }
    end(status)
}

/// How much stack the program's file says a thread has.
pub fn program_stack_size() -> u64 {
    const MEGABYTE: u64 = 1 << 20;
    // SAFETY: the kernel has checked the headers, or it wouldn't run.
    let size = unsafe {
        let base = (*nt::peb()).image_base_address;
        let optional = base.add(base.add(0x3C).cast::<u32>().read_unaligned() as usize + 24);
        optional.add(72).cast::<u64>().read_unaligned() // SizeOfStackReserve
    };
    if size == 0 { MEGABYTE } else { size.min(1024 * MEGABYTE) }
}

// ------------------------------------------------------------
// What programs ask about modules
// ------------------------------------------------------------

/// Where the DLL or program of that name is, if it's loaded. A path before the
/// name isn't looked at. Without an ending it's a DLL.
///
/// SAFETY: the caller's string, and room for the answer.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn LdrGetDllHandle(
    _path: *const u16,
    _characteristics: *const u32,
    name: *const UnicodeString,
    base: *mut *mut u8,
) -> Status {
    let units = unsafe { core::slice::from_raw_parts((*name).buffer, (*name).length as usize / 2) };
    let mut name = file_name(units);
    match name.iter().position(|&c| c == b'.') {
        None => name.extend(b".dll"),
        // A dot at the end says that there's no ending.
        Some(at) if at + 1 == name.len() => _ = name.pop(),
        Some(_) => {}
    }
    let found = running(|running| {
        running.loader.modules.iter().find(|module| module.name.eq_ignore_ascii_case(&name)).map(|module| module.base)
    });
    let Some(found) = found else { return Status::DLL_NOT_FOUND };
    unsafe { *base = found };
    Status::SUCCESS
}

/// The module at `base`.
fn module_at(base: *mut u8) -> Option<Rc<Module>> {
    running(|running| running.loader.modules.iter().find(|module| module.base == base).cloned())
}

/// Where a function is: by its name, or by its number if that's NULL.
///
/// SAFETY: as above.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn LdrGetProcedureAddress(
    base: *mut u8,
    name: *const AnsiString,
    number: u32,
    address: *mut *mut u8,
) -> Status {
    // Reading the module's name counts who has it, which needs the lock.
    locked(|| {
        let Some(module) = module_at(base) else { return Status::DLL_NOT_FOUND };
        let (wanted, status) = if name.is_null() {
            (Wanted::Number(number), Status::ORDINAL_NOT_FOUND)
        } else {
            let name = unsafe { core::slice::from_raw_parts((*name).buffer, (*name).length as usize) };
            (Wanted::Name(name), Status::ENTRYPOINT_NOT_FOUND)
        };
        let Some(found) = running(|running| running.loader.find(&module, wanted, 0)) else { return status };
        unsafe { *address = found };
        Status::SUCCESS
    })
}

/// A DLL doesn't want to be told of threads. One with thread-local variables
/// has to be.
#[unsafe(no_mangle)]
pub extern "system" fn LdrDisableThreadCalloutsForDll(base: *mut u8) -> Status {
    locked(|| match module_at(base) {
        None => Status::DLL_NOT_FOUND,
        Some(module) if module.part(THREAD_LOCALS).is_some() => Status::NOT_SUPPORTED,
        Some(module) => {
            module.quiet.set(true);
            Status::SUCCESS
        }
    })
}

/// What's after the last `\` or `/`.
fn file_name(path: &[u16]) -> Vec<u8> {
    let from = path.iter().rposition(|&unit| unit == b'\\' as u16 || unit == b'/' as u16).map_or(0, |at| at + 1);
    path[from..].iter().map(|&unit| if unit < 128 { unit as u8 } else { b'?' }).collect()
}

/// The program's file name, for messages.
fn program_name() -> Vec<u8> {
    // SAFETY: the kernel made the string, as long as it says.
    file_name(unsafe {
        let path = &(*nt::parameters()).image_path_name;
        core::slice::from_raw_parts(path.buffer, path.length as usize / 2)
    })
}

/// Where the process starts.
#[unsafe(no_mangle)]
pub extern "system" fn LdrInitializeThunk() -> ! {
    let peb = nt::peb();
    threads::find_out();
    heap::make_process_heap();
    threads::add_this();
    // Threads that a DLL starts wait for this to be done.
    let program = locked(|| {
        let mut loader = Loader { modules: Vec::new(), ready: Vec::new(), with_locals: Vec::new(), done: false };
        loader.add(&raw const __ImageBase as *mut u8, b"ntdll.dll", false);
        // SAFETY: the kernel filled it in.
        let program = loader.add(unsafe { (*peb).image_base_address }, &program_name(), true);
        loader.prepare(&program);
        loader.done = true;
        running(|running| running.loader = loader);
        make_thread_locals();
        while let Some(module) = running(|running| {
            let module = running.loader.ready.get(running.started)?.clone();
            running.started += 1;
            Some(module)
        }) {
            if !module.call(PROCESS_ATTACH) {
                let (program, dll) = (Text(&program.name), Text(&module.name));
                give_up(Status::DLL_INIT_FAILED, format_args!("{program}: {dll} couldn't start"));
            }
        }
        program
    });
    let Some(entry) = program.entry() else { program.damaged() };
    // SAFETY: that's what the file says its start is.
    let start: extern "system" fn(*mut Peb) -> Status = unsafe { core::mem::transmute(entry) };
    // Like any thread's function: others may go on after it.
    RtlExitUserThread(start(peb))
}
