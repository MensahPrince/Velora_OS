// ============================================================
// Velora's UEFI loader: the program a PC's firmware starts, as
// \EFI\BOOT\BOOTX64.EFI on a FAT partition. The kernel is inside it.
//
// It does what the `bootloader` crate does when started by a BIOS, so the
// kernel can't tell the difference (apart from src/handoff.rs):
//
// - The kernel's segments at the addresses it's linked for (at the top of all),
//   with their permissions.
// - All of physical memory from `PHYSICAL_OFFSET`, in 2 MiB pages.
// - A `BootInfo` at `INFO`, with the memory the kernel may use, and its
//   stack after that.
// - 0xA0000 to 0x100000 at the same addresses, for VGA's memory.
//
// Built for a USB stick (scripts/make-stick.sh), it also reads the files into
// memory, from \VELORA\FILES.PAK on the volume it was itself started from,
// and tells the kernel where they are. The kernel then leaves every disk
// alone.
//
// It calls the firmware directly, by the offsets and numbers in the UEFI
// specification: it needs too few of its functions for a library.
// ============================================================

#![no_std]
#![no_main]

#[path = "../../src/handoff.rs"]
mod handoff;

use bootloader::bootinfo::{BootInfo, FrameRange, MemoryMap, MemoryRegion, MemoryRegionType};
use core::arch::{asm, global_asm};
use core::ffi::c_void;
use core::ptr::null_mut;
use handoff::{Handoff, Screen};

static KERNEL: &[u8] = include_bytes!(env!("VELORA_KERNEL"));

/// Whether this is the loader for a USB stick.
const STICK: bool = option_env!("VELORA_STICK").is_some();

const PAGE: u64 = 4096;
const LARGE_PAGE: u64 = 2 << 20;
/// Where the `BootInfo` goes, then a page left out, then the stack: the
/// same places the BIOS loader ends up choosing.
const INFO: u64 = 0x100_0000_0000;
const STACK_PAGES: u64 = 512;
const PHYSICAL_OFFSET: u64 = 0x180_0000_0000;

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const LARGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;

type Status = usize;
type Handle = *mut c_void;

/// `EFI_LOADER_DATA`: what this keeps for the kernel is asked for as this.
const LOADER_DATA: u32 = 2;
/// `EFI_ACPI_RECLAIM_MEMORY`: where the ACPI tables are.
const ACPI_TABLES: u32 = 9;
/// `EFI_LOADER_CODE`, which strict firmware lets run: this program itself.
const LOADER_CODE: u32 = 1;

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);
const GRAPHICS: Guid = Guid(0x9042a9de, 0x23dc, 0x4a38, [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a]);
const LOADED_IMAGE: Guid = Guid(0x5b1b31a1, 0x9562, 0x11d2, [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
const FILE_SYSTEM: Guid = Guid(0x964e5b22, 0x6459, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
const SMBIOS: Guid = Guid(0xeb9d2d31, 0x2d88, 0x11d3, [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d]);
const SMBIOS_3: Guid = Guid(0xf2fd1544, 0x9794, 0x4a2c, [0x99, 0x2e, 0xe5, 0xbb, 0xcf, 0x20, 0xe3, 0x94]);
const ACPI_2: Guid = Guid(0x8868e871, 0xe4f1, 0x11d3, [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81]);

#[repr(C)]
struct SystemTable {
    header: [u8; 24],
    vendor: *const u16,
    revision: u32,
    console_in: [usize; 2],
    console_out_handle: Handle,
    console_out: *mut TextOutput,
    console_error: [usize; 2],
    runtime: *const c_void,
    boot: *const BootServices,
    table_count: usize,
    tables: *const ConfigurationTable,
}

#[repr(C)]
struct ConfigurationTable {
    kind: Guid,
    table: u64,
}

#[repr(C)]
struct TextOutput {
    reset: usize,
    output: extern "efiapi" fn(*mut TextOutput, *const u16) -> Status,
}

/// The functions used, among the ones that aren't.
#[repr(C)]
struct BootServices {
    header: [u8; 24],
    _priority: [usize; 2],
    /// (how: 0 anywhere, 1 ending below `address`; kind; pages; address)
    allocate_pages: extern "efiapi" fn(u32, u32, usize, *mut u64) -> Status,
    _free_pages: usize,
    memory_map: extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> Status,
    _5_to_15: [usize; 11],
    handle_protocol: extern "efiapi" fn(Handle, *const Guid, *mut *mut c_void) -> Status,
    _17_to_25: [usize; 9],
    exit: extern "efiapi" fn(Handle, usize) -> Status,
    _27: usize,
    stall: extern "efiapi" fn(usize) -> Status,
    watchdog: extern "efiapi" fn(usize, u64, usize, *const u16) -> Status,
    _30_to_36: [usize; 7],
    locate_protocol: extern "efiapi" fn(*const Guid, *mut c_void, *mut *mut c_void) -> Status,
}

/// About this program.
#[repr(C)]
struct LoadedImage {
    _revision_to_system: [usize; 3],
    /// What it was read from.
    device: Handle,
}

#[repr(C)]
struct FileSystem {
    revision: u64,
    open_volume: extern "efiapi" fn(*mut FileSystem, *mut *mut File) -> Status,
}

/// An open file or directory.
#[repr(C)]
struct File {
    revision: u64,
    /// (this; the new one; its name; how: 1 to read; attributes)
    open: extern "efiapi" fn(*mut File, *mut *mut File, *const u16, u64, u64) -> Status,
    close: extern "efiapi" fn(*mut File) -> Status,
    _delete: usize,
    /// (this; how much, and how much it was; where to)
    read: extern "efiapi" fn(*mut File, *mut usize, *mut u8) -> Status,
}

#[repr(C)]
struct Graphics {
    functions: [usize; 3],
    mode: *const GraphicsMode,
}

#[repr(C)]
struct GraphicsMode {
    modes: u32,
    mode: u32,
    info: *const ModeInfo,
    info_size: usize,
    base: u64,
    size: usize,
}

#[repr(C)]
struct ModeInfo {
    version: u32,
    width: u32,
    height: u32,
    /// 0: red first, 1: blue first; the others can't be drawn to simply.
    format: u32,
    masks: [u32; 4],
    stride: u32,
}

/// One entry of the firmware's memory map. They may be longer than this.
#[derive(Clone, Copy)]
#[repr(C)]
struct Descriptor {
    kind: u32,
    start: u64,
    _virtual: u64,
    pages: u64,
    _attributes: u64,
}

struct Firmware {
    system: *const SystemTable,
}

impl Firmware {
    fn boot(&self) -> &BootServices {
        unsafe { &*(*self.system).boot }
    }

    fn print(&self, text: &str) {
        let out = unsafe { (*self.system).console_out };
        if out.is_null() {
            return;
        }
        for byte in text.bytes() {
            let one = [byte as u16, 0];
            unsafe { ((*out).output)(out, one.as_ptr()) };
        }
    }

    /// Say why it won't work, and stop there, so it can be read.
    fn fail(&self, why: &str) -> ! {
        self.print("Velora can't start: ");
        self.print(why);
        self.print("\r\n");
        loop {
            (self.boot().stall)(1_000_000);
        }
    }

    /// `count` pages of zeros, for the kernel to have.
    fn pages(&self, count: u64) -> u64 {
        let mut address = 0;
        if (self.boot().allocate_pages)(0, LOADER_DATA, count as usize, &mut address) != 0 {
            self.fail("not enough memory");
        }
        unsafe { core::ptr::write_bytes(address as *mut u8, 0, (count * PAGE) as usize) };
        address
    }
}

/// The kernel's page tables, as they're made. The firmware has all memory
/// at its physical address.
struct Tables<'a> {
    firmware: &'a Firmware,
    root: u64,
}

impl Tables<'_> {
    /// The entry for `address` in the table at `level` (1 for 4 KiB pages, 2
    /// for 2 MiB), making the tables above it.
    fn entry(&self, address: u64, level: u32) -> &mut u64 {
        let mut table = self.root;
        let mut at = 4;
        loop {
            let index = address >> (12 + 9 * (at - 1)) & 0x1FF;
            let entry = unsafe { &mut *((table + index * 8) as *mut u64) };
            if at == level {
                return entry;
            }
            if *entry & PRESENT == 0 {
                *entry = self.firmware.pages(1) | PRESENT | WRITABLE;
            }
            table = *entry & ADDRESS;
            at -= 1;
        }
    }

    fn map(&self, address: u64, physical: u64, flags: u64) {
        *self.entry(address, 1) = physical | PRESENT | flags;
    }

    /// Physical memory from `start` to `end`, in the map of all of it.
    fn map_physical(&self, start: u64, end: u64) {
        for physical in (start & !(LARGE_PAGE - 1)..end).step_by(LARGE_PAGE as usize) {
            *self.entry(PHYSICAL_OFFSET + physical, 2) = physical | PRESENT | WRITABLE | LARGE;
        }
    }
}

fn number<const N: usize>(at: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes[..N].copy_from_slice(&KERNEL[at..at + N]);
    u64::from_le_bytes(bytes)
}

/// Load the kernel, a static ELF program, and map it. Returns where it
/// starts.
fn load_kernel(firmware: &Firmware, tables: &Tables) -> u64 {
    if KERNEL[..6] != *b"\x7fELF\x02\x01" {
        firmware.fail("there's no kernel in it");
    }
    let (headers, size, count) = (number::<8>(32) as usize, number::<2>(54) as usize, number::<2>(56) as usize);
    for header in (0..count).map(|i| headers + i * size) {
        const LOAD: u64 = 1;
        if number::<4>(header) != LOAD {
            continue;
        }
        let flags = number::<4>(header + 4);
        let [offset, address, file_size, memory_size] = [8, 16, 32, 40].map(|field| number::<8>(header + field));
        let mut permissions = 0;
        if flags & 1 == 0 {
            permissions |= NO_EXECUTE;
        }
        if flags & 2 != 0 {
            permissions |= WRITABLE;
        }
        // The linker starts each segment in a page of its own.
        let first = address & !(PAGE - 1);
        let pages = (address + memory_size - first).div_ceil(PAGE);
        let memory = firmware.pages(pages);
        let data = &KERNEL[offset as usize..(offset + file_size) as usize];
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), (memory + address - first) as *mut u8, data.len()) };
        for page in 0..pages {
            if *tables.entry(first + page * PAGE, 1) != 0 {
                firmware.fail("the kernel's segments overlap");
            }
            tables.map(first + page * PAGE, memory + page * PAGE, permissions);
        }
    }
    number::<8>(24)
}

/// The screen, as the firmware set it up.
fn find_screen(firmware: &Firmware) -> (Screen, u64) {
    let none = Screen { base: 0, width: 0, height: 0, stride: 0, red_first: 0 };
    let mut found: *mut c_void = null_mut();
    if (firmware.boot().locate_protocol)(&GRAPHICS, null_mut(), &mut found) != 0 || found.is_null() {
        return (none, 0);
    }
    let mode = unsafe { &*(*(found as *const Graphics)).mode };
    let info = unsafe { &*mode.info };
    if info.format > 1 || mode.base == 0 {
        return (none, 0);
    }
    let screen =
        Screen { base: mode.base, width: info.width, height: info.height, stride: info.stride, red_first: (info.format == 0) as u32 };
    (screen, info.stride as u64 * info.height as u64 * 4)
}

/// Where one of the firmware's tables is, or 0.
fn find_table(firmware: &Firmware, kind: &Guid) -> u64 {
    let system = unsafe { &*firmware.system };
    (0..system.table_count)
        .map(|i| unsafe { &*system.tables.add(i) })
        .find(|table| (table.kind.0, table.kind.1, table.kind.2, table.kind.3) == (kind.0, kind.1, kind.2, kind.3))
        .map_or(0, |table| table.table)
}

/// CRC-32, as zlib has it, over what `add` is given.
struct Checksum {
    table: [u32; 256],
    value: u32,
}

impl Checksum {
    fn new() -> Checksum {
        let table = core::array::from_fn(|i| (0..8).fold(i as u32, |value, _| value >> 1 ^ if value & 1 != 0 { 0xEDB8_8320 } else { 0 }));
        Checksum { table, value: !0 }
    }

    fn add(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.value = self.value >> 8 ^ self.table[(self.value as u8 ^ byte) as usize];
        }
    }
}

/// The files' volume, read from the USB stick into memory: where, and how
/// big. The file has only the parts that aren't zeros:
///
/// - `PACK_MAGIC`; the CRC-32 of all that comes after it (4 bytes); how many
///   parts there are (4); the volume's size (8);
/// - each part's place in the volume and its length (8 each);
/// - the parts, one after another.
fn load_files(firmware: &Firmware, image: Handle) -> (u64, u64) {
    const PACK_MAGIC: &[u8] = b"VELORA FILES v01";
    const HEADER: usize = 32;
    // Some firmware can't read much at once.
    const MOST: u64 = 1 << 20;

    let protocol = |handle: Handle, which: &Guid| {
        let mut found: *mut c_void = null_mut();
        if (firmware.boot().handle_protocol)(handle, which, &mut found) != 0 || found.is_null() {
            firmware.fail("the firmware can't read the USB stick");
        }
        found
    };
    // The stick itself, not whatever else has files.
    let device = unsafe { (*(protocol(image, &LOADED_IMAGE) as *const LoadedImage)).device };
    let volume = protocol(device, &FILE_SYSTEM) as *mut FileSystem;
    let (mut root, mut file): (*mut File, *mut File) = (null_mut(), null_mut());
    if unsafe { ((*volume).open_volume)(volume, &mut root) } != 0 {
        firmware.fail("the firmware can't read the USB stick");
    }
    let mut name = [0u16; 32];
    for (to, from) in name.iter_mut().zip("\\VELORA\\FILES.PAK".encode_utf16()) {
        *to = from;
    }
    if unsafe { ((*root).open)(root, &mut file, name.as_ptr(), 1, 0) } != 0 {
        firmware.fail("there's no \\VELORA\\FILES.PAK on the USB stick");
    }

    let mut checksum = Checksum::new();
    // Safety, for all of these: `to` is memory got for this, with room.
    let read = |to: u64, length: u64| {
        let mut done = 0;
        while done < length {
            let mut count = (length - done).min(MOST) as usize;
            if unsafe { ((*file).read)(file, &mut count, (to + done) as *mut u8) } != 0 || count == 0 {
                firmware.fail("FILES.PAK can't be read, or part of it is missing");
            }
            done += count as u64;
        }
    };
    let bytes = |at: u64, length: u64| unsafe { core::slice::from_raw_parts(at as *const u8, length as usize) };
    let field = |at: u64| unsafe { (at as *const u64).read() };

    let header = firmware.pages(1);
    read(header, HEADER as u64);
    let start = bytes(header, HEADER as u64);
    let sum = u32::from_le_bytes([start[16], start[17], start[18], start[19]]);
    let parts = u32::from_le_bytes([start[20], start[21], start[22], start[23]]) as u64;
    let size = field(header + 24);
    if start[..16] != *PACK_MAGIC || parts > 1 << 20 || size > 1 << 40 {
        firmware.fail("FILES.PAK isn't one of Velora's");
    }
    checksum.add(&start[20..]);
    let list = firmware.pages((parts * 16).div_ceil(PAGE).max(1));
    read(list, parts * 16);
    checksum.add(bytes(list, parts * 16));

    let memory = firmware.pages(size.div_ceil(PAGE).max(1));
    let part = |i: u64| (field(list + i * 16), field(list + i * 16 + 8));
    let total = (0..parts).map(|i| part(i).1).fold(0, u64::saturating_add).max(1);
    let (mut done, mut dots) = (0u64, 0);
    firmware.print("Velora: reading the files into memory ");
    for (at, length) in (0..parts).map(part) {
        if at.checked_add(length).is_none_or(|end| end > size) {
            firmware.fail("FILES.PAK is damaged");
        }
        // A long part takes a while: say how far it is as it goes.
        for from in (0..length).step_by(MOST as usize) {
            let count = (length - from).min(MOST);
            read(memory + at + from, count);
            checksum.add(bytes(memory + at + from, count));
            done += count;
            while dots < done * 20 / total {
                firmware.print(".");
                dots += 1;
            }
        }
    }
    if !checksum.value != sum {
        firmware.fail("FILES.PAK is damaged: copy it to the USB stick again");
    }
    unsafe {
        ((*file).close)(file);
        ((*root).close)(root);
    }
    firmware.print(" done\r\n");
    (memory, size)
}

/// Room for the firmware's memory map: PCs' have a few hundred entries.
#[repr(C, align(16))]
struct MapBuffer([u8; 128 << 10]);
static mut MAP: MapBuffer = MapBuffer([0; 128 << 10]);

/// The firmware's memory map, and the key that proves it's the latest.
fn read_map(firmware: &Firmware) -> (impl Iterator<Item = Descriptor> + Clone + use<>, usize) {
    let buffer = &raw mut MAP as *mut u8;
    let (mut size, mut key, mut step, mut version) = (size_of::<MapBuffer>(), 0, 0, 0);
    if (firmware.boot().memory_map)(&mut size, buffer, &mut key, &mut step, &mut version) != 0 || step == 0 {
        firmware.fail("the firmware won't say what memory there is");
    }
    ((0..size / step).map(move |i| unsafe { (buffer.add(i * step) as *const Descriptor).read_unaligned() }), key)
}

/// Whether memory of `kind` is the kernel's to use once the firmware is
/// done: free, or used by the firmware's own start, or this program.
fn usable(kind: u32) -> bool {
    const BOOT_CODE: u32 = 3;
    const BOOT_DATA: u32 = 4;
    const FREE: u32 = 7;
    matches!(kind, LOADER_CODE | BOOT_CODE | BOOT_DATA | FREE)
}

/// Tell the kernel which memory it may use. Its list is short, so
/// neighbours are joined, and if there are still too many, the largest are
/// kept. The first MiB is left alone: old firmware writes there.
fn memory_map(map: impl Iterator<Item = Descriptor> + Clone) -> MemoryMap {
    const MOST: usize = 60;
    let mut list = [(0u64, 0u64); MOST];
    let mut count = 0;
    let mut from = 1 << 20;
    // The firmware's needn't be in order: the next one up each time.
    while let Some(next) = map.clone().filter(|d| usable(d.kind) && d.start + d.pages * PAGE > from).min_by_key(|d| d.start) {
        let (start, end) = (next.start.max(from), next.start + next.pages * PAGE);
        from = end;
        if count > 0 && list[count - 1].1 == start {
            list[count - 1].1 = end;
        } else if count < MOST {
            list[count] = (start, end);
            count += 1;
        } else if let Some(smallest) = (0..MOST).min_by_key(|&i| list[i].1 - list[i].0)
            && list[smallest].1 - list[smallest].0 < end - start
        {
            list.copy_within(smallest + 1.., smallest);
            list[MOST - 1] = (start, end);
        }
    }
    let mut out = MemoryMap::new();
    for &(start, end) in &list[..count] {
        out.add_region(MemoryRegion { range: FrameRange::new(start, end), region_type: MemoryRegionType::Usable });
    }
    out
}

unsafe fn read_msr(register: u32) -> u64 {
    let (low, high): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") register, out("eax") low, out("edx") high, options(nomem, nostack)) };
    (high as u64) << 32 | low as u64
}

unsafe fn write_msr(register: u32, value: u64) {
    unsafe { asm!("wrmsr", in("ecx") register, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nostack)) };
}

/// Have the processor take interrupts from the old interrupt controllers,
/// which are what the kernel uses, as a BIOS leaves it; and stop the
/// firmware's own timer.
unsafe fn old_interrupts() {
    const APIC_BASE: u32 = 0x1B;
    let base = unsafe { read_msr(APIC_BASE) };
    if base & 1 << 11 == 0 {
        return; // off: they're connected directly
    }
    let write = |register: u64, value: u32| unsafe {
        if base & 1 << 10 != 0 {
            write_msr(0x800 + (register >> 4) as u32, value as u64);
        } else {
            (((base & ADDRESS) + register) as *mut u32).write_volatile(value);
        }
    };
    // On, with false alarms at the vector the kernel has for the old
    // controllers' own.
    write(0xF0, 1 << 8 | 0x2F);
    write(0x320, 1 << 16); // the timer: off
    write(0x350, 0x700); // the first pin: from the old controllers
    write(0x360, 0x400); // the second: non-maskable
}

// The last steps, from a page that's at the same address in the firmware's
// tables and the kernel's: to the kernel's tables and stack, and into it.
// rdi: the BootInfo, rsi: where to start, rdx: the stack, rcx: the tables.
global_asm!(
    ".global velora_leap",
    ".global velora_leap_end",
    "velora_leap:",
    "mov rax, cr4", // forget the firmware's pages, global ones too
    "and rax, ~0x80",
    "mov cr4, rax",
    "mov cr3, rcx",
    "mov rsp, rdx",
    "xor eax, eax",
    "mov ds, ax",
    "mov es, ax",
    "mov fs, ax",
    "mov gs, ax",
    "mov ss, ax",
    "xor ebp, ebp",
    "push rax", // as if called
    "jmp rsi",
    "velora_leap_end:",
);

unsafe extern "C" {
    static velora_leap: u8;
    static velora_leap_end: u8;
}

#[unsafe(no_mangle)]
extern "efiapi" fn efi_main(image: Handle, system: *const SystemTable) -> Status {
    let firmware = Firmware { system };
    (firmware.boot().watchdog)(0, 0, 0, core::ptr::null()); // it has 5 minutes otherwise
    let cr4: u64;
    unsafe { asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack)) };
    if cr4 & 1 << 12 != 0 {
        firmware.fail("the firmware uses 5-level page tables");
    }
    let (screen, screen_size) = find_screen(&firmware);
    let acpi = find_table(&firmware, &ACPI_2);
    let smbios = [&SMBIOS_3, &SMBIOS].into_iter().map(|kind| find_table(&firmware, kind)).find(|address| *address != 0).unwrap_or(0);

    let (files, files_size) = if STICK { load_files(&firmware, image) } else { (0, 0) };
    if STICK {
        // It stays on the screen until the kernel draws there: if this is
        // the last that's seen, that never happened.
        firmware.print("Velora: starting the kernel\r\n");
    }

    let tables = Tables { firmware: &firmware, root: firmware.pages(1) };
    let entry = load_kernel(&firmware, &tables);

    // All memory, and at least the first 4 GiB, where most devices are; and
    // the screen, wherever that is. One top-level entry's worth at most.
    const REACH: u64 = 512 << 30;
    let (map, _) = read_map(&firmware);
    let top = map.filter(|d| usable(d.kind) || d.kind == LOADER_DATA || d.kind == ACPI_TABLES).map(|d| d.start + d.pages * PAGE).max().unwrap_or(0);
    tables.map_physical(0, top.clamp(4 << 30, REACH));
    if screen.base != 0 && screen.base + screen_size <= REACH {
        tables.map_physical(screen.base, screen.base + screen_size);
    }
    for address in (0xA0000..0x100000).step_by(PAGE as usize) {
        tables.map(address, address, WRITABLE);
    }

    let info = firmware.pages(1);
    tables.map(INFO, info, WRITABLE | NO_EXECUTE);
    let stack = firmware.pages(STACK_PAGES);
    for page in 0..STACK_PAGES {
        tables.map(INFO + (2 + page) * PAGE, stack + page * PAGE, WRITABLE | NO_EXECUTE);
    }
    let stack_top = INFO + (2 + STACK_PAGES) * PAGE;

    // Below 640 KiB, where it's in nobody's way. Two, for the kernel to
    // start the other cores in afterwards.
    let mut leap = 0x9_FFFF;
    if (firmware.boot().allocate_pages)(1, LOADER_CODE, 2, &mut leap) != 0 || leap == 0 {
        firmware.fail("no memory below 640 KiB");
    }
    tables.map(leap, leap, 0);
    unsafe {
        let code = &raw const velora_leap;
        let length = (&raw const velora_leap_end).offset_from(code) as usize;
        core::ptr::copy_nonoverlapping(code, leap as *mut u8, length);
    }

    // The key is only good if nothing has changed since; the firmware may
    // need a second try, and nothing else may be asked of it then.
    let mut tries = 0;
    let map = loop {
        let (map, key) = read_map(&firmware);
        if (firmware.boot().exit)(image, key) == 0 {
            break map;
        }
        tries += 1;
        if tries == 8 {
            firmware.fail("the firmware won't let go");
        }
    };
    unsafe {
        asm!("cli", options(nomem, nostack));
        old_interrupts();
        (info as *mut BootInfo).write(BootInfo::new(memory_map(map), None, 0, PHYSICAL_OFFSET));
        ((info + handoff::OFFSET as u64) as *mut Handoff).write(Handoff { magic: handoff::MAGIC, screen, acpi, smbios, files, files_size, low_pages: leap });
        // No-execute pages.
        const EFER: u32 = 0xC000_0080;
        write_msr(EFER, read_msr(EFER) | 1 << 11);
        asm!("jmp {}", in(reg) leap, in("rdi") INFO, in("rsi") entry, in("rdx") stack_top, in("rcx") tables.root, options(noreturn));
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // Whether the firmware is still there to say so isn't known here.
    loop {
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}

const _: () = assert!(size_of::<BootInfo>() <= handoff::OFFSET && handoff::OFFSET + size_of::<Handoff>() <= PAGE as usize);
