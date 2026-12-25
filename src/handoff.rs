// ============================================================
// handoff.rs
// What Velora's UEFI loader (uefi/) tells the kernel besides the `bootloader`
// crate's `BootInfo`: where the screen's pixels are, as the firmware set
// them up, where the ACPI and SMBIOS tables start, and where the files are, if the
// loader has read them into memory. It's in the same page as the
// `BootInfo`, further on. The BIOS loader leaves whatever was there, so it
// counts only if it starts with `MAGIC`.
//
// The loader is built from this very file too, so the two always agree.
// ============================================================

/// How far into the `BootInfo`'s page it is.
pub const OFFSET: usize = 3072;
pub const MAGIC: [u8; 16] = *b"VELORA UEFI v004";

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Handoff {
    pub magic: [u8; 16],
    pub screen: Screen,
    /// The physical address of ACPI's root pointer, or 0.
    pub acpi: u64,
    /// The same for SMBIOS's: see src/smbios.rs.
    pub smbios: u64,
    /// The physical address of a volume with the files, and its size in
    /// bytes; or 0, if they're on a disk. When they're in memory, the
    /// kernel mustn't touch any disk: the machine's own belongs to someone.
    pub files: u64,
    pub files_size: u64,
    /// The physical address of two pages below 640 KiB that nobody uses once
    /// the kernel runs. The first is mapped at that same address, as code.
    pub low_pages: u64,
}

/// A screen made of pixels, 32 bits each.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Screen {
    /// The physical address of the first pixel, or 0 if there's no screen.
    pub base: u64,
    pub width: u32,
    pub height: u32,
    /// Pixels from the start of one line to the start of the next.
    pub stride: u32,
    /// Whether red comes first in memory, rather than blue: 0 or 1.
    pub red_first: u32,
}

impl Handoff {
    /// The one after the `BootInfo` at `info`, if the UEFI loader made it.
    ///
    /// # Safety
    /// `info` must be the start of the `BootInfo`'s own page.
    #[allow(dead_code)] // the loader has no use for it
    pub unsafe fn after(info: *const u8) -> Option<Handoff> {
        let handoff = unsafe { (info.add(OFFSET) as *const Handoff).read_unaligned() };
        (handoff.magic == MAGIC).then_some(handoff)
    }
}
